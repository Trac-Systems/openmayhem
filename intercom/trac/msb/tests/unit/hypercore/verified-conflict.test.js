import test from 'brittle'
import Hypercore from 'hypercore'
import Verifier from 'hypercore/lib/verifier.js'
import crypto from 'hypercore-crypto'
import b4a from 'b4a'

const evidenceKey = 'hypercore/conflict-evidence/v1'

async function openCore(t, key) {
    const core = new Hypercore(await t.tmp(), key)
    await core.ready()
    t.teardown(() => core.close(), { order: 1 })
    return core
}

test('conflict comparison authenticates the same prefix for ordinary Merkle proof formats', async t => {
    const writer = await openCore(t)
    const offline = await openCore(t, writer.key)
    await writer.append(['a', 'b', 'c', 'd', 'e', 'f', 'g'])
    for (const length of [1, 4, 5, 7]) {
        const upgrade = { start: 0, length }
        for (const request of [{ upgrade }, { upgrade, block: { index: length - 1, nodes: 0 } }]) {
            const proof = await writer.proof(request)
            proof.manifest = writer.manifest
            const witness = await offline.core._verifiedConflictProof(proof)
            t.alike(witness.prefixRoot, await writer.treeHash(length), 'exact comparison prefix')
            t.alike(witness.signedRoot, await writer.treeHash(), 'actual signed head')
            const verified = await offline.verifyFullyRemote({
                fork: proof.fork, manifest: writer.manifest, upgrade: witness.upgrade
            })
            t.is(verified.length, writer.length)
            t.alike(verified.hash(), witness.signedRoot, 'tree-only evidence is independently verifiable')
        }
    }
    t.is(offline.length, 0, 'verification leaves the offline reader empty')
})

test('different signed head lengths compare at the common prefix in both directions', async t => {
    const writer = await openCore(t)
    const follower = await openCore(t, writer.key)
    await writer.append(['a', 'b', 'c'])
    const upgrade = { start: 0, length: 3 }
    const earlier = await writer.proof({ upgrade })
    earlier.manifest = writer.manifest
    await follower.applyProof(earlier)
    await writer.append(['d', 'e'])
    const later = await writer.proof({ upgrade })
    t.is(follower.length, 3)
    t.is(writer.length, 5)
    t.is(await follower.core.checkConflict(later, null), false)
    t.is(await writer.core.checkConflict(earlier, null), false)
    t.absent(follower.core.header.frozen)
    t.absent(writer.core.header.frozen)
})

test('a manifest prologue and the signed head are distinct comparison lengths', async t => {
    const source = await openCore(t)
    await source.append(['a', 'b'])
    const keyPair = crypto.keyPair()
    const prologue = { length: source.length, hash: await source.treeHash() }
    const writer = new Hypercore(await t.tmp(), {
        keyPair, manifest: { signers: [{ publicKey: keyPair.publicKey }], prologue }
    })
    await writer.ready()
    t.teardown(() => writer.close(), { order: 1 })
    await writer.core.copyPrologue(source.state)
    await writer.append(['c', 'd'])
    const proof = await writer.proof({ upgrade: { start: 0, length: writer.length } })
    t.is(proof.upgrade.length, prologue.length)
    const witness = await writer.core._verifiedConflictProof(proof)
    t.alike(witness.prefixRoot, prologue.hash)
    t.alike(witness.signedRoot, await writer.treeHash())
    t.is(await writer.core.checkConflict(proof, null), false, 'matching full heads')
    await writer.append('e')
    t.is(await writer.core.checkConflict(proof, null), false, 'matching historical prologue')
    t.absent(writer.core.header.frozen)
})

test('an agreed writer prefix resumes an outstanding read on an idle connection', async t => {
    const writer = await openCore(t)
    const follower = await openCore(t, writer.key)
    await writer.append(['a', 'b', 'c', 'd'])
    const a = writer.replicate(true, { keepAlive: false })
    const b = follower.replicate(false, { keepAlive: false })
    a.on('error', () => {})
    b.on('error', () => {})
    t.teardown(() => { a.destroy(); b.destroy() }, { order: 0 })
    a.pipe(b).pipe(a)
    await follower.get(0, { timeout: 5000 })
    const peer = follower.peers[0]
    peer.paused = true
    const pending = follower.get(3, { timeout: 5000 })
    const proof = await writer.proof({ upgrade: { start: 0, length: 3 } })
    t.is(await follower.core.checkConflict(proof, peer), false)
    t.is(peer.paused, false)
    t.alike(await pending, b4a.from('d'))
    t.absent(follower.core.header.frozen)
    t.is(await follower.getUserData(evidenceKey), null)
})

test('a different signer and a local fork change cannot establish a writer conflict', async t => {
    const writer = await openCore(t)
    const other = await openCore(t)
    await writer.append('a')
    await other.append('b')
    const peer = { paused: true }
    const foreign = await other.proof({ upgrade: { start: 0, length: 1 } })
    t.is(await writer.core.checkConflict(foreign, peer), true, 'the unverified peer remains paused')
    t.is(peer.paused, true)
    t.absent(writer.core.header.frozen)

    const proof = await writer.proof({ upgrade: { start: 0, length: 1 } })
    const checking = Object.create(writer.core)
    const state = checking.state = Object.create(writer.core.state)
    let unlocked = false
    state.mutex = { lock() { state.fork++ }, unlock() { unlocked = true } }
    t.is(await checking.checkConflict(proof, null), false, 'a stale comparison is discarded')
    t.ok(unlocked)
    t.absent(writer.core.header.frozen)
    t.is(await writer.getUserData(evidenceKey), null)
})

test('the conflict record retains independently readable public Merkle witnesses after reopening', async t => {
    const directory = await t.tmp()
    const first = new Hypercore(directory)
    const second = await openCore(t)
    await first.ready()
    t.teardown(() => first.close(), { order: 1 })
    await first.append(['a', 'b'])
    await second.append(['x', 'y', 'z'])
    const upgrade = { start: 0, length: 1 }
    const p = await first.proof({ upgrade })
    const q = await second.proof({ upgrade })
    const local = await first.core._verifiedConflictProof(p)
    const remote = await second.core._verifiedConflictProof(q)
    // Independent test identities stand in for the two verdicts. Exercise the
    // decision and durable storage separately from the cryptographic tests above.
    const decision = Object.create(first.core)
    decision.header = { ...first.core.header }
    decision._verifiedConflictProof = async proof => proof === q ? remote : local
    let closed = 0
    decision._onconflict = async () => { closed++ }
    const peer = { remotePublicKey: b4a.alloc(32, 7), paused: true }
    await Promise.all([decision.checkConflict(q, peer), decision.checkConflict(q, peer)])
    t.ok(decision.header.frozen)
    t.is(closed, 1, 'concurrent decisions trigger one close')
    t.is(peer.paused, true)
    const key = first.key
    const manifest = first.manifest
    await first.close()
    const reopened = new Hypercore(directory, key)
    await reopened.ready()
    t.teardown(() => reopened.close(), { order: 1 })
    const record = JSON.parse(b4a.toString(await reopened.getUserData(evidenceKey), 'utf8'))
    t.is(record.length, 1)
    t.is(record.fork, 0)
    t.is(record.key, b4a.toString(key, 'hex'))
    t.is(record.peer, b4a.toString(peer.remotePublicKey, 'hex'))
    const savedManifest = Verifier.decodeManifest(b4a.from(record.manifest, 'hex'))
    t.alike(Verifier.encodeManifest(savedManifest), Verifier.encodeManifest(manifest))
    const decodeNode = node => ({ ...node, hash: b4a.from(node.hash, 'hex') })
    for (const [core, signer, evidence] of [[reopened, savedManifest, record.local], [second, second.manifest, record.remote]]) {
        const check = await core.verifyFullyRemote({
            manifest: signer, fork: record.fork, upgrade: {
                start: 0, length: record.length, signature: b4a.from(evidence.signature, 'hex'),
                nodes: evidence.nodes.map(decodeNode), additionalNodes: evidence.additionalNodes.map(decodeNode)
            }
        })
        t.is(check.length, evidence.signedLength)
        t.is(b4a.toString(check.hash(), 'hex'), evidence.signedRoot)
        t.is(b4a.toString(await core.treeHash(record.length), 'hex'), evidence.prefixRoot)
    }
})
