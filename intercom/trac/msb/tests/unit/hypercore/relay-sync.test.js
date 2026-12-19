import test from 'brittle'
import Hypercore from 'hypercore'

async function signedUpgrade(writer, start) {
    const proof = await writer.proof({ upgrade: { start, length: writer.length - start } })
    proof.manifest = writer.manifest
    return proof
}

async function waitForSync(reader, length, acknowledged) {
    const deadline = Date.now() + 5000
    while (Date.now() < deadline) {
        const peer = reader.peers[0]
        if (peer?.remoteLength === length && peer.lengthAcked === acknowledged) return peer
        await new Promise(resolve => setTimeout(resolve, 10))
    }
    const peer = reader.peers[0]
    throw new Error(`Expected SYNC length/ack ${length}/${acknowledged}, got ${peer?.remoteLength}/${peer?.lengthAcked}`)
}

async function setupRelay(t) {
    const writer = new Hypercore(await t.tmp())
    await writer.ready()
    const reader = new Hypercore(await t.tmp(), writer.key, { eagerUpgrade: false })
    const relay = new Hypercore(await t.tmp(), writer.key, { eagerUpgrade: false })
    t.teardown(() => Promise.all([writer.close(), relay.close(), reader.close()]), { order: 1 })
    await Promise.all([reader.ready(), relay.ready()])

    // Both replicas start with authentic signed heads. The relay has only the
    // tree roots for its own head, so it cannot yet supply the reader's proof.
    await writer.append('a')
    await reader.applyProof(await signedUpgrade(writer, 0))
    await writer.append('b')
    const nextReaderHead = await signedUpgrade(writer, reader.length)
    await writer.append(['c', 'd'])
    await relay.applyProof(await signedUpgrade(writer, 0))

    const a = relay.replicate(true, { keepAlive: false })
    const b = reader.replicate(false, { keepAlive: false })
    t.teardown(() => { a.destroy(); b.destroy() }, { order: 0 })
    a.pipe(b).pipe(a)
    const peer = await waitForSync(reader, relay.length, reader.length)
    t.is(peer.remoteCanUpgrade, false, 'the relay announces its length before it can supply a proof')
    return { writer, relay, reader, nextReaderHead }
}

test('a relay advertises its new signed length when its proof availability stays unchanged', async t => {
    const { writer, relay, reader } = await setupRelay(t)
    await writer.append(['e', 'f'])
    await relay.applyProof(await signedUpgrade(writer, relay.length))
    t.is(relay.length, 6)
    const peer = await waitForSync(reader, 6, 1)
    t.is(peer.remoteCanUpgrade, false)
    t.is(reader.length, 1, 'learning the new length preserves the signed head of the reader')
})

test('a relay acknowledges a newer reader head while its own signed length stays unchanged', async t => {
    const { relay, reader, nextReaderHead } = await setupRelay(t)
    await reader.applyProof(nextReaderHead)
    t.is(reader.length, 2)
    const peer = await waitForSync(reader, 4, 2)
    t.is(peer.remoteCanUpgrade, false)
    t.is(relay.length, 4)
})
