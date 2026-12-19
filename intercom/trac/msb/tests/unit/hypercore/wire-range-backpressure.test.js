import test from 'brittle'
import b4a from 'b4a'
import c from 'compact-encoding'
import Replicator from 'hypercore/lib/replicator.js'
import messages from 'hypercore/lib/messages.js'
import Protomux from 'protomux'
import streamx from 'streamx'

const tick = () => new Promise((resolve) => setImmediate(resolve))
const prefix = (length) => ({ drop: false, start: 0, length })

function createPeer(mux, channel) {
    const core = {
        state: { fork: 0, length: 0 },
        header: { hints: { contiguousLength: 0 } },
        skipBitfield: null,
        bitfield: { get: () => false, getBitfield: () => null, want: () => [] }
    }
    const replicator = Object.assign(Object.create(Replicator.prototype), {
        core,
        stats: { wireRange: { tx: 0 }, wireBitfield: { tx: 0 }, wireSync: { tx: 0 } },
        _ifAvailable: 0,
        _active: 0,
        isDownloading: () => true
    })
    const peer = new Replicator.Peer(replicator, mux, channel)
    peer.remoteOpened = true
    return peer
}

function append(peer, length) {
    peer.core.state.length = length
    peer.core.header.hints.contiguousLength = length
}

function createChannel(mux, onrange) {
    const channel = mux.createChannel({
        protocol: 'test/wire-range-backpressure',
        id: b4a.alloc(0),
        ondrain: (session) => session.userData?.ondrain()
    })
    for (let index = 0; index < 8; index++) channel.addMessage({ encoding: c.raw })
    channel.addMessage({ encoding: messages.wire.range, onmessage: onrange })
    return channel
}

for (const source of ['broadcastRange', 'onwant']) {
    test('wireRange coalesces ' + source + ' prefixes until the transport drains', async (t) => {
        let heldWrite
        let blocked = true
        let sender
        const received = []
        const receiver = new streamx.Duplex({
            write(buffer, callback) {
                sender.push(buffer)
                callback(null)
            }
        })
        sender = new streamx.Duplex({
            highWaterMark: 8,
            write(buffer, callback) {
                receiver.push(buffer)
                if (blocked) heldWrite = callback
                else callback(null)
            }
        })
        t.teardown(() => {
            sender.destroy()
            receiver.destroy()
        })

        const mux = new Protomux(sender)
        const channel = createChannel(mux)
        const peer = createPeer(mux, channel)
        const receiverChannel = createChannel(new Protomux(receiver), (range) => received.push(range))
        channel.open()
        receiverChannel.open()
        await tick()
        t.is(typeof heldWrite, 'function', 'the first write is held by the transport')
        t.is(mux.drained, false, 'the mux reports backpressure')
        const queued = sender._writableState.queue.length

        for (let length = 1; length <= 100; length++) {
            append(peer, length)
            if (source === 'broadcastRange') peer.broadcastRange(length - 1, 1, false)
            else peer.onwant({ start: 0, length })
        }
        t.is(sender._writableState.queue.length, queued, 'the pending prefixes add no frames')
        t.is(peer.stats.wireRange.tx, 0, 'deferred prefixes did not count as sends')

        const corked = source === 'onwant'
        if (corked) mux.cork()
        blocked = false
        heldWrite(null)
        await tick()
        if (corked) {
            t.alike(received, [], 'drain retains the prefix in the existing mux batch')
            mux.uncork()
            await tick()
        }
        t.alike(received, [prefix(100)], 'one prefix reaches the peer after drain')
        t.is(peer.stats.wireRange.tx, 1, 'one prefix was sent')
        t.is(mux.drained, true, 'the sender drained')
        t.absent(channel.closed, 'the replication channel remains open')
        t.absent(sender.destroyed, 'the transport remains connected')

        append(peer, 101)
        peer.broadcastRange(100, 1, false)
        await tick()
        t.alike(received, [prefix(100), prefix(101)], 'healthy writes still advertise immediately')
    })
}

function recordPeer() {
    const sent = []
    const mux = { stream: {}, drained: false, cork() {}, uncork() {} }
    const channel = { closed: false, messages: [] }
    const peer = createPeer(mux, channel)
    peer.wireRange = { send: (range) => sent.push(['range', range]) }
    peer.wireBitfield = { send: ({ start }) => sent.push(['bitfield', start]) }
    peer.wireSync = { send: ({ fork, length }) => sent.push(['sync', { fork, length }]) }
    return { mux, peer, sent }
}

test('wireRange preserves prefix ordering before drop, sparse ranges and bitfields', (t) => {
    const { mux, peer, sent } = recordPeer()
    append(peer, 30)
    peer.broadcastRange(29, 1, false)
    t.alike(sent, [], 'the prefix is pending')

    peer.core.header.hints.contiguousLength = 10
    peer.broadcastRange(10, 1, true)
    peer.onwant({ start: 0, length: 2 })
    peer.broadcastRange(21, 1, false)
    peer.onwant({ start: 0, length: 2 })
    const beforeBitfield = [
        ['range', prefix(30)],
        ['range', { drop: true, start: 10, length: 1 }],
        ['range', prefix(10)],
        ['range', { drop: false, start: 21, length: 1 }]
    ]
    peer.onwant({ start: 20, length: 1 })
    t.alike(sent, beforeBitfield, 'a want with no bitfield response keeps the newest prefix pending')

    peer.core.bitfield.want = () => [{ start: 0, bitfield: new Uint32Array([1]) }]
    peer.onwant({ start: 20, length: 1 })
    mux.drained = true
    peer.ondrain()
    t.alike(sent, [...beforeBitfield, ['range', prefix(10)], ['bitfield', 0]],
        'each real availability update follows the prior prefix once')
})

test('wireRange flushes the pending prefix ahead of a new fork sync', (t) => {
    const { mux, peer, sent } = recordPeer()
    append(peer, 20)
    peer.broadcastRange(19, 1, false)

    peer.core.state.fork = 1
    append(peer, 3)
    peer.signalUpgrade()
    const sendRange = peer.wireRange.send
    peer.wireRange.send = (range) => {
        sendRange(range)
        mux.drained = false
    }
    mux.drained = true
    peer.ondrain()
    t.alike(sent, [['range', prefix(20)]], 'the old prefix fills the buffer before the sync')

    mux.drained = true
    peer.ondrain()
    t.alike(sent, [['range', prefix(20)], ['sync', { fork: 1, length: 3 }]])
})

test('same-fork pending range waits for the next drain if sync fills the buffer', (t) => {
    const { mux, peer, sent } = recordPeer()
    append(peer, 20)
    peer.broadcastRange(19, 1, false)
    peer.signalUpgrade()
    const sendSync = peer.wireSync.send
    peer.wireSync.send = (state) => {
        sendSync(state)
        mux.drained = false
    }
    mux.drained = true
    peer.ondrain()
    t.alike(sent, [['sync', { fork: 0, length: 20 }]])

    mux.drained = true
    peer.ondrain()
    t.alike(sent, [['sync', { fork: 0, length: 20 }], ['range', prefix(20)]])
})

test('closing a channel discards its pending range', (t) => {
    const { mux, peer, sent } = recordPeer()
    peer.replicator._removePeer = () => {}
    append(peer, 20)
    peer.broadcastRange(19, 1, false)
    t.ok(peer._pendingRange, 'a prefix waits for drain')

    peer.channel.closed = true
    peer.onclose(false)
    mux.drained = true
    peer.ondrain()
    t.is(peer._pendingRange, null, 'the pending prefix is cleared')
    t.alike(sent, [], 'closing sends no delayed announcement')
})
