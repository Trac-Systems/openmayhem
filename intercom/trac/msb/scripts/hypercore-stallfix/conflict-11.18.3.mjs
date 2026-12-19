// Compare two independently authenticated, canonical prefix proofs before freezing a core.
// Both compact witnesses remain available to the operator for an offline comparison.
export default {
    version: '11.18.3',
    file: 'lib/core.js',
    label: 'verified conflict prefixes',
    originalSha256: 'fd624503861432ed452fe3079c3b01571636b5e7176c28c023c8e31cf07e6693',
    patchedSha256: 'c70442a583ad7816e21a3966d457ba2d94d197399df0978330ee824faff535f5',
    edits: [
        [
            String.raw`const crypto = require('hypercore-crypto')`,
            String.raw`const crypto = require('hypercore-crypto')
const flat = require('flat-tree')`
        ],
        [
            String.raw`  async checkConflict(proof, from) {
    if (this.state.length < proof.upgrade.length || proof.fork !== this.state.fork) {
      // out of date this proof - ignore for now
      return false
    }

    // sanity check -> no manifest, no way to verify
    if (!this.header.manifest) {
      return false
    }

    const batch = MerkleTree.verifyFullyRemote(this.state, proof)

    try {
      this._verifyBatchUpgrade(batch, proof.manifest)
    } catch {
      return true
    }

    const roots = await MerkleTree.getRootsFromStorage(this.storage, proof.upgrade.length)
    const remoteTreeHash = crypto.tree(proof.upgrade.nodes)
    const localTreeHash = crypto.tree(roots)

    try {
      const rx = this.state.storage.read()
      const treeProofPromise = MerkleTree.proof(this.state, rx, {
        block: null,
        hash: null,
        seek: null,
        upgrade: {
          start: 0,
          length: proof.upgrade.length
        }
      })

      rx.tryFlush()

      const treeProof = await treeProofPromise

      const verifyBatch = MerkleTree.verifyFullyRemote(this.state, await treeProof.settle())
      this._verifyBatchUpgrade(verifyBatch, this.header.manifest)
    } catch {
      return true
    }

    // both proofs are valid, now check if they forked
    if (b4a.equals(localTreeHash, remoteTreeHash)) return false

    await this.state.mutex.lock()

    try {
      const tx = this.state.createWriteBatch()

      this.header.frozen = true

      tx.setAuth({
        key: this.header.key,
        discoveryKey: this.discoveryKey,
        manifest: this.header.manifest,
        keyPair: this.header.keyPair,
        frozen: true
      })

      await this.state.flush()
    } finally {
      this.state.mutex.unlock()
    }

    // tmp log so we can see these
    const id = b4a.toString(this.discoveryKey, 'hex')
    console.log(
      '[hypercore] conflict detected in ' +
        id +
        ' (writable=' +
        !!this.header.keyPair +
        ',quorum=' +
        this.header.manifest.quorum +
        ')'
    )
    await this._onconflict(proof)
    return true
  }`,
            String.raw`  async _verifiedConflictProof(proof) {
    const signed = MerkleTree.verifyFullyRemote(this.state, proof)
    this._verifyBatchUpgrade(signed, proof.manifest || this.header.manifest)

    // Build an upgrade-only witness from nodes in this verified batch. A block or
    // seek proof can supply a prefix root that is absent from upgrade.nodes.
    const nodes = new Map(signed.nodes.map(node => [node.index, node]))
    const reader = { getTreeNode: index => nodes.get(index) || null }
    const length = proof.upgrade.length
    const witness = await conflictPrefixProof(signed, reader, length, proof.manifest || this.header.manifest)
    const checked = MerkleTree.verifyFullyRemote(this.state, witness)
    if (witness.upgrade.length !== length || checked.length !== signed.length ||
        checked.fork !== signed.fork || !b4a.equals(checked.hash(), signed.hash())) {
      throw INVALID_CHECKSUM('Conflict proof does not match signed head', this.discoveryKey)
    }

    return {
      prefixRoot: crypto.tree(witness.upgrade.nodes),
      signedRoot: signed.hash(),
      signedLength: signed.length,
      headProof: signedHeadProof(signed, proof.manifest || this.header.manifest),
      upgrade: witness.upgrade
    }
  }

  async checkConflict(proof, from) {
    const { start, length } = proof.upgrade
    if (start !== 0 || !Number.isSafeInteger(length) || length < 1) return true
    if (!this.header.manifest || this.state.length < length || this.state.fork !== proof.fork) return false

    let remote
    try {
      remote = await this._verifiedConflictProof(proof)
    } catch {
      return true
    }

    let conflict
    await this.state.mutex.lock()
    try {
      // The local fork may have changed while verification or the lock was pending.
      if (this.state.fork !== proof.fork || this.state.length < length) return false
      if (this.header.frozen) return true

      let local
      try {
        // Sparse followers may lack old interior nodes. At equal signed lengths
        // the two head commitments already cover the entire common history.
        if (this.state.length === remote.signedLength && length !== remote.signedLength) {
          proof = remote.headProof
          remote = { ...remote, prefixRoot: remote.signedRoot, upgrade: proof.upgrade }
        }
        if (this.state.length === proof.upgrade.length) {
          local = await this._verifiedConflictProof(signedHeadProof(this.state, this.header.manifest))
        } else {
          const localProof = await conflictPrefixProof(this.state, this.state.storage.read(), length, this.header.manifest)
          local = await this._verifiedConflictProof(localProof)
        }
        if (local.upgrade.length !== remote.upgrade.length) return true
      } catch {
        return true
      }
      conflict = !b4a.equals(local.prefixRoot, remote.prefixRoot)
      if (conflict) await this._freezeConflict(proof, from, local, remote)
    } finally {
      this.state.mutex.unlock()
    }
    if (conflict) {
      await this._onconflict(proof)
      return true
    }

    // The conflict reply completes no normal request. Schedule pending reads
    // now, even when this connection has no other traffic to wake it.
    if (from && from.paused && !from.removed) {
      from.paused = false
      this.replicator.updatePeer(from)
    }
    return false
  }

  async _freezeConflict(proof, from, local, remote) {
    this.header.frozen = true
    const id = b4a.toString(this.discoveryKey, 'hex')
    const evidence = JSON.stringify({
      version: 1, utc: new Date().toISOString(), key: b4a.toString(this.header.key, 'hex'),
      discoveryKey: id, fork: proof.fork, length: proof.upgrade.length,
      manifest: b4a.toString(Verifier.encodeManifest(this.header.manifest), 'hex'),
      peer: from && from.remotePublicKey ? b4a.toString(from.remotePublicKey, 'hex') : null,
      local: conflictEvidence(local), remote: conflictEvidence(remote)
    })
    console.log('[hypercore] conflict detected in ' + id +
      ' (writable=' + !!this.header.keyPair + ',quorum=' + this.header.manifest.quorum + ') ' + evidence)
    try {
      const tx = this.state.createWriteBatch()
      tx.setAuth({
        key: this.header.key, discoveryKey: this.discoveryKey, manifest: this.header.manifest,
        keyPair: this.header.keyPair, frozen: true
      })
      tx.putUserData('hypercore/conflict-evidence/v1', b4a.from(evidence))
      await this.state.flush()
    } catch (err) {
      this.state._clearActiveBatch()
      console.error('[hypercore] could not persist conflict evidence:', err.message)
    }
  }`
        ],
        [
            String.raw`function parseHeader(info) {`,
            String.raw`function signedHeadProof(tree, manifest) {
  return {
    fork: tree.fork, manifest,
    upgrade: { start: 0, length: tree.length, nodes: tree.roots, additionalNodes: [], signature: tree.signature }
  }
}

async function conflictPrefixProof(tree, reader, length, manifest) {
  if (length === tree.length) return signedHeadProof(tree, manifest)
  // A normal request starting at zero may be shortened to the manifest prologue.
  // Read the exact prefix roots and ask for the signed extension from that prefix.
  const roots = Promise.all(flat.fullRoots(2 * length).map(i => reader.getTreeNode(i)))
  const request = MerkleTree.proof(tree, reader, { upgrade: { start: length, length: tree.length - length } })
  if (reader.tryFlush) reader.tryFlush()
  const [nodes, extension] = await Promise.all([roots, request.then(treeProof => treeProof.settle())])
  const delta = extension.upgrade
  if (!delta || delta.start !== length || delta.length !== tree.length - length || nodes.some(node => !node)) {
    throw INVALID_CHECKSUM('Incomplete conflict proof for the requested prefix')
  }
  return {
    fork: tree.fork, manifest,
    upgrade: { start: 0, length, nodes, additionalNodes: delta.nodes, signature: tree.signature }
  }
}

function conflictEvidence({ prefixRoot, signedRoot, signedLength, upgrade }) {
  const node = ({ index, size, hash }) => ({ index, size, hash: b4a.toString(hash, 'hex') })
  return {
    prefixRoot: b4a.toString(prefixRoot, 'hex'), signedRoot: b4a.toString(signedRoot, 'hex'), signedLength,
    signature: upgrade.signature ? b4a.toString(upgrade.signature, 'hex') : null,
    nodes: upgrade.nodes.map(node), additionalNodes: upgrade.additionalNodes.map(node)
  }
}

function parseHeader(info) {`
        ]
    ]
}
