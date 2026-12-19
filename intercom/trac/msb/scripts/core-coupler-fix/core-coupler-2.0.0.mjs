// OPENMAYHEM-COUPLERFIX patch set for core-coupler 2.0.0 (index.js). Applied by apply.mjs in this folder.
//
// v1 - bounded wait for half-open channels.
// Upstream `_hasMuxer` awaits protomux `channel.fullyOpened()`. That promise settles when the channel opens (true) or
// closes (false) and never while the channel stays half-open (we sent open, the peer never answered). The suspended
// update() / _couple() / _onpeeradd() call then keeps its Hypercore session and that core's buffers until the whole
// connection closes, which on long-lived connections never happens.
// The patch bounds that wait: a channel that has neither opened nor closed after 10 s counts as "not open", the same
// answer upstream gives for a closed or missing channel. Within 10 s the answer is exactly upstream's.
// One promise reaction per channel (not per call) and a 10 s unref'd timer per waiting call.
//
// v2 - closed sessions leave `coupled`.
// Autobase adds a bootstrap writer's Hypercore session with coupler.add(core) and, when it garbage-collects that writer
// (Writer._close -> core.close()), never calls coupler.remove(core) (Writer._removeCouple exists but is never called;
// same in autobase 7.28.2). The next time the writer is needed Autobase opens a NEW session and adds that one, so every
// close/reopen left one closed session (and its buffers) in the `coupled` Set for the process lifetime. CrossDEX reader:
// 562 of 608 live Hypercore session objects were closed sessions held only by CoreCoupler.coupled.
// The patch: add() ignores a session that is already closed; a coupled session is dropped from `coupled` when it emits
// 'close'; remove() and destroy() detach that listener. A closed session can not replicate again, so it never decides
// anything useful: it only made update()/_onpeeradd() call wakeup for a core this node no longer has open.
//
// What the answers influence: only whether Autobase sends a wakeup announce (a hint the receiver re-checks; its content
// is this node's own unflushed writers, independent of which core triggered it). No data, signing or ordering path reads
// it. No wire-format change: patched and unpatched nodes interoperate.

const V1_EDITS = [
    [
        "const safetyCatch = require('safety-catch')\n",
        "const safetyCatch = require('safety-catch')\n" +
        "\n" +
        "// OPENMAYHEM-COUPLERFIX v1: bounded wait for half-open channels (see trac-msb/trac-peer scripts/core-coupler-fix)\n" +
        "const COUPLERFIX_OPEN_WAIT_MS = 10000\n" +
        "const couplerfixWaiters = new WeakMap()\n" +
        "\n" +
        "function couplerfixFullyOpened (ch) {\n" +
        "  if (ch.opened) return Promise.resolve(true)\n" +
        "  if (ch.closed) return Promise.resolve(false)\n" +
        "\n" +
        "  let waiters = couplerfixWaiters.get(ch)\n" +
        "  if (waiters === undefined) {\n" +
        "    waiters = new Set()\n" +
        "    couplerfixWaiters.set(ch, waiters)\n" +
        "    const settle = (opened) => {\n" +
        "      if (couplerfixWaiters.get(ch) === waiters) couplerfixWaiters.delete(ch)\n" +
        "      for (const done of [...waiters]) done(opened)\n" +
        "    }\n" +
        "    ch.fullyOpened().then((opened) => settle(opened === true), () => settle(false))\n" +
        "  }\n" +
        "\n" +
        "  return new Promise((resolve) => {\n" +
        "    let timer = null\n" +
        "    const done = (opened) => {\n" +
        "      if (!waiters.delete(done)) return\n" +
        "      clearTimeout(timer)\n" +
        "      resolve(opened)\n" +
        "    }\n" +
        "    waiters.add(done)\n" +
        "    timer = setTimeout(() => done(false), COUPLERFIX_OPEN_WAIT_MS)\n" +
        "    if (typeof timer.unref === 'function') timer.unref()\n" +
        "  })\n" +
        "}\n"
    ],
    [
        "    if (ch) return ch.fullyOpened()\n",
        "    if (ch) return couplerfixFullyOpened(ch)\n"
    ],
    [
        "    if (cha) return cha.fullyOpened()\n",
        "    if (cha) return couplerfixFullyOpened(cha)\n"
    ]
]

const V2_EDITS = [
    ...V1_EDITS,
    [
        "module.exports = class CoreCoupler {\n",
        "// OPENMAYHEM-COUPLERFIX v2: a coupled session leaves `coupled` when it closes (Autobase never removes the session of\n" +
        "// a writer it closes; each close/reopen kept one closed session and its buffers forever). coupler -> Map(core -> fn)\n" +
        "const couplerfixOnClose = new WeakMap()\n" +
        "\n" +
        "function couplerfixDropOnClose (coupler, core) {\n" +
        "  if (typeof core.once !== 'function') return\n" +
        "  let byCore = couplerfixOnClose.get(coupler)\n" +
        "  if (byCore === undefined) {\n" +
        "    byCore = new Map()\n" +
        "    couplerfixOnClose.set(coupler, byCore)\n" +
        "  }\n" +
        "  if (byCore.has(core)) return\n" +
        "  const onclose = () => {\n" +
        "    if (byCore.get(core) === onclose) byCore.delete(core)\n" +
        "    coupler.coupled.delete(core)\n" +
        "  }\n" +
        "  byCore.set(core, onclose)\n" +
        "  core.once('close', onclose)\n" +
        "}\n" +
        "\n" +
        "function couplerfixForget (coupler, core) {\n" +
        "  const byCore = couplerfixOnClose.get(coupler)\n" +
        "  if (byCore === undefined) return\n" +
        "  const onclose = byCore.get(core)\n" +
        "  if (onclose === undefined) return\n" +
        "  byCore.delete(core)\n" +
        "  if (typeof core.off === 'function') core.off('close', onclose)\n" +
        "}\n" +
        "\n" +
        "module.exports = class CoreCoupler {\n"
    ],
    [
        "  add (core) {\n" +
        "    const added = this.coupled.size\n" +
        "    this.coupled.add(core)\n" +
        "    if (added !== this.coupled.size) this._couple(core)\n" +
        "  }\n" +
        "\n" +
        "  remove (core) {\n" +
        "    this.coupled.delete(core)\n" +
        "  }\n" +
        "\n" +
        "  destroy () {\n" +
        "    this.target.off('peer-add', this._onpeeraddBound)\n" +
        "  }\n",
        "  add (core) {\n" +
        "    if (core.closed === true) return // OPENMAYHEM-COUPLERFIX v2: a closed session can not replicate again\n" +
        "    const added = this.coupled.size\n" +
        "    this.coupled.add(core)\n" +
        "    if (added !== this.coupled.size) {\n" +
        "      couplerfixDropOnClose(this, core)\n" +
        "      this._couple(core)\n" +
        "    }\n" +
        "  }\n" +
        "\n" +
        "  remove (core) {\n" +
        "    this.coupled.delete(core)\n" +
        "    couplerfixForget(this, core)\n" +
        "  }\n" +
        "\n" +
        "  destroy () {\n" +
        "    this.target.off('peer-add', this._onpeeraddBound)\n" +
        "    for (const core of this.coupled) couplerfixForget(this, core)\n" +
        "  }\n"
    ]
]

export default {
    version: '2.0.0',
    file: 'index.js',
    label: 'v2',
    originalSha256: '6047ba255abb26315770d2b42cf8f6f3a0a79f0c3b0633b8bddb6869ddc14329',
    patchedSha256: 'bd444593ebcd9673d2e8f7da0f61921e9d7cf977fbb58e434b53191324b0b229',
    edits: V2_EDITS,
    // earlier revisions of this fix that apply.mjs upgrades in place (undo to the original, check, apply this revision)
    previous: [
        {
            label: 'v1',
            patchedSha256: '916f4542c8b2e06a6ff7cb25d491106721b4219cfcb2b28ea7f6615e898a2f57',
            edits: V1_EDITS
        }
    ]
}
