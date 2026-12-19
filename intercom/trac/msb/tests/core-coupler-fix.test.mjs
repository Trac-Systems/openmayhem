// Tests for scripts/core-coupler-fix (install-time core-coupler 2.0.0 patch: v1 bounded wait, v2 closed sessions leave).
// Run: node --expose-gc --test tests/core-coupler-fix.test.mjs
import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { createRequire } from 'node:module'
import { spawn } from 'node:child_process'
import { EventEmitter } from 'node:events'
import { fileURLToPath } from 'node:url'
import {
    applyPatchSet, unapplyPatchSet, sha256Hex, run, findCouplerCopies, loadPatchSets
} from '../scripts/core-coupler-fix/apply.mjs'
import SET from '../scripts/core-coupler-fix/core-coupler-2.0.0.mjs'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const require = createRequire(path.join(root, 'package.json'))
const APPLY = path.join(root, 'scripts', 'core-coupler-fix', 'apply.mjs')
const WAIT_MS = 10000

function installedOriginal() {
    const file = path.join(path.dirname(require.resolve('core-coupler/package.json')), 'index.js')
    let text = fs.readFileSync(file, 'utf8')
    if (sha256Hex(text) === SET.patchedSha256) text = unapplyPatchSet(text, SET)
    for (const prev of SET.previous) if (sha256Hex(text) === prev.patchedSha256) text = unapplyPatchSet(text, prev)
    assert.equal(sha256Hex(text), SET.originalSha256, 'installed core-coupler is neither the original nor our patched 2.0.0')
    return text
}

const ORIGINAL = installedOriginal()
const PATCHED = applyPatchSet(ORIGINAL, SET)
const V1 = SET.previous.find((p) => p.label === 'v1')
const PATCHED_V1 = applyPatchSet(ORIGINAL, V1)
const SAFETY_CATCH = path.dirname(require.resolve('safety-catch/package.json'))

function tmpdir(t) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ccfix-'))
    t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
    return dir
}

function writePkg(dir, name, version, extra = {}) {
    fs.mkdirSync(dir, { recursive: true })
    fs.writeFileSync(path.join(dir, 'package.json'), JSON.stringify({ name, version, ...extra }))
}

function writeCoupler(dir, text, version = '2.0.0') {
    writePkg(dir, 'core-coupler', version, { main: 'index.js' })
    fs.writeFileSync(path.join(dir, 'index.js'), text)
}

// fixture: app -> hoisted core-coupler + trac-msb -> nested autobase -> nested core-coupler
function fixtureTree(t, { hoisted = ORIGINAL, nested = ORIGINAL, nestedVersion = '2.0.0' } = {}) {
    const dir = tmpdir(t)
    writePkg(dir, 'trac-peer', '0.0.0-test')
    writeCoupler(path.join(dir, 'node_modules', 'core-coupler'), hoisted)
    fs.symlinkSync(SAFETY_CATCH, path.join(dir, 'node_modules', 'safety-catch'))
    const msb = path.join(dir, 'node_modules', 'trac-msb')
    writePkg(msb, 'trac-msb', '0.0.0-test')
    const ab = path.join(msb, 'node_modules', 'autobase')
    writePkg(ab, 'autobase', '7.20.1')
    writeCoupler(path.join(ab, 'node_modules', 'core-coupler'), nested, nestedVersion)
    return {
        dir,
        hoisted: path.join(dir, 'node_modules', 'core-coupler', 'index.js'),
        nested: path.join(ab, 'node_modules', 'core-coupler', 'index.js')
    }
}

const quietLog = () => {}
function collect() {
    const lines = []
    return { lines, log: (l) => lines.push(l), warn: (l) => lines.push(l) }
}

test('patch set: exact original text, v2 = v1 + 2 edits, both reversible, markers present', async () => {
    const sets = await loadPatchSets()
    assert.equal(sets.get('2.0.0'), SET)
    assert.equal(SET.label, 'v2')
    assert.equal(SET.edits.length, 5)
    assert.deepEqual(SET.edits.slice(0, 3), V1.edits)
    assert.equal(sha256Hex(PATCHED), SET.patchedSha256)
    assert.equal(unapplyPatchSet(PATCHED, SET), ORIGINAL)
    assert.equal(sha256Hex(PATCHED_V1), V1.patchedSha256)
    assert.equal(unapplyPatchSet(PATCHED_V1, V1), ORIGINAL)
    assert.ok(PATCHED.includes('OPENMAYHEM-COUPLERFIX v1'))
    assert.ok(PATCHED.includes('OPENMAYHEM-COUPLERFIX v2'))
    assert.equal(PATCHED.split('fullyOpened()').length - 1, 1, 'only the helper calls fullyOpened()')
    assert.throws(() => applyPatchSet(PATCHED, SET), /exactly once/)
})

test('apply: patches every copy (hoisted + nested via trac-msb/autobase), then idempotent', async (t) => {
    const f = fixtureTree(t)
    const copies = findCouplerCopies(f.dir).map((c) => c.dir).sort()
    assert.deepEqual(copies, [path.dirname(f.hoisted), path.dirname(f.nested)].map((p) => fs.realpathSync(p)).sort())

    const first = await run({ packageDir: f.dir, log: quietLog, warn: quietLog })
    assert.equal(first.ok, true)
    assert.deepEqual(first.results.map((r) => r.state), ['patched', 'patched'])
    assert.equal(sha256Hex(fs.readFileSync(f.hoisted, 'utf8')), SET.patchedSha256)
    assert.equal(sha256Hex(fs.readFileSync(f.nested, 'utf8')), SET.patchedSha256)

    const c = collect()
    const second = await run({ packageDir: f.dir, ...c })
    assert.equal(second.ok, true)
    assert.equal(c.lines.filter((l) => l.includes('already patched')).length, 2)
    assert.equal((await run({ packageDir: f.dir, check: true, log: quietLog, warn: quietLog })).ok, true)
    assert.equal(fs.readdirSync(path.dirname(f.hoisted)).filter((n) => n.includes('.tmp')).length, 0)
})

test('apply: unexpected content refuses loudly and writes nothing for that copy', async (t) => {
    const changed = ORIGINAL.replace('return Promise.resolve(false)', 'return Promise.resolve(false) ')
    const f = fixtureTree(t, { nested: changed })
    const c = collect()
    const res = await run({ packageDir: f.dir, ...c })
    assert.equal(res.ok, false)
    assert.ok(c.lines.some((l) => l.includes('ERROR') && l.includes('Refusing to patch')))
    assert.equal(fs.readFileSync(f.nested, 'utf8'), changed)
})

test('apply: a different revision of this fix is named as such and refused', async (t) => {
    const other = PATCHED.replace('COUPLERFIX_OPEN_WAIT_MS = 10000', 'COUPLERFIX_OPEN_WAIT_MS = 20000')
    const f = fixtureTree(t, { hoisted: other })
    const c = collect()
    const res = await run({ packageDir: f.dir, ...c })
    assert.equal(res.ok, false)
    assert.ok(c.lines.some((l) => l.includes('different core-coupler-fix revision')))
    assert.equal(fs.readFileSync(f.hoisted, 'utf8'), other)
})

test('apply: copies with the earlier revision v1 are upgraded to v2 (exact undo + redo), then idempotent', async (t) => {
    const f = fixtureTree(t, { hoisted: PATCHED_V1 })
    const c = collect()
    const res = await run({ packageDir: f.dir, ...c })
    assert.equal(res.ok, true, c.lines.join('\n'))
    assert.deepEqual(res.results.map((r) => r.state), ['patched', 'patched'])
    assert.ok(c.lines.some((l) => l.includes('upgraded from v1')))
    assert.equal(fs.readFileSync(f.hoisted, 'utf8'), PATCHED)
    assert.equal(fs.readFileSync(f.nested, 'utf8'), PATCHED)
    assert.equal((await run({ packageDir: f.dir, check: true, log: quietLog, warn: quietLog })).ok, true)
})

test('apply: --check names a copy that still has v1 and writes nothing', async (t) => {
    const f = fixtureTree(t, { hoisted: PATCHED_V1, nested: PATCHED })
    const c = collect()
    const res = await run({ packageDir: f.dir, check: true, ...c })
    assert.equal(res.ok, false)
    assert.ok(c.lines.some((l) => l.includes('NOT patched to v2') && l.includes('earlier revision v1')))
    assert.equal(fs.readFileSync(f.hoisted, 'utf8'), PATCHED_V1)
})

test('apply: a changed v1 copy is not mistaken for v1 and is refused', async (t) => {
    const changedV1 = PATCHED_V1.replace('COUPLERFIX_OPEN_WAIT_MS = 10000', 'COUPLERFIX_OPEN_WAIT_MS = 10001')
    const f = fixtureTree(t, { hoisted: changedV1 })
    const c = collect()
    const res = await run({ packageDir: f.dir, ...c })
    assert.equal(res.ok, false)
    assert.ok(c.lines.some((l) => l.includes('different core-coupler-fix revision')))
    assert.equal(fs.readFileSync(f.hoisted, 'utf8'), changedV1)
})

test('apply: other core-coupler version warns and is left alone', async (t) => {
    const f = fixtureTree(t, { nestedVersion: '2.0.1' })
    const c = collect()
    const res = await run({ packageDir: f.dir, ...c })
    assert.equal(res.ok, true)
    assert.ok(c.lines.some((l) => l.includes('WARNING') && l.includes('2.0.1') && l.includes('NOT patched')))
    assert.equal(fs.readFileSync(f.nested, 'utf8'), ORIGINAL)
    assert.equal(sha256Hex(fs.readFileSync(f.hoisted, 'utf8')), SET.patchedSha256)
})

test('apply: --check reports an unpatched copy without writing', async (t) => {
    const f = fixtureTree(t)
    const res = await run({ packageDir: f.dir, check: true, log: quietLog, warn: quietLog })
    assert.equal(res.ok, false)
    assert.equal(fs.readFileSync(f.hoisted, 'utf8'), ORIGINAL)
})

function runApplyProcess(packageDir) {
    // the CLI resolves packageDir from its own location, so run a copy of the scripts folder inside the fixture
    return new Promise((resolve) => {
        const p = spawn(process.execPath, [path.join(packageDir, 'scripts', 'core-coupler-fix', 'apply.mjs'), '--quiet'], { stdio: 'pipe' })
        let out = ''
        p.stdout.on('data', (d) => { out += d })
        p.stderr.on('data', (d) => { out += d })
        p.on('close', (code) => resolve({ code, out }))
    })
}

test('apply: concurrent runs (trac-msb + trac-peer postinstall) end patched, no tmp files left', async (t) => {
    const f = fixtureTree(t)
    fs.cpSync(path.dirname(APPLY), path.join(f.dir, 'scripts', 'core-coupler-fix'), { recursive: true })
    const runs = await Promise.all(Array.from({ length: 6 }, () => runApplyProcess(f.dir)))
    for (const r of runs) assert.equal(r.code, 0, r.out)
    assert.equal(sha256Hex(fs.readFileSync(f.hoisted, 'utf8')), SET.patchedSha256)
    assert.equal(sha256Hex(fs.readFileSync(f.nested, 'utf8')), SET.patchedSha256)
    for (const file of [f.hoisted, f.nested]) {
        assert.equal(fs.readdirSync(path.dirname(file)).filter((n) => n.includes('.tmp')).length, 0)
    }
})

// ---- behaviour of the patched CoreCoupler (fake protomux channels with protomux 3.x fullyOpened semantics) ----

class FakeChannel {
    constructor() {
        this.opened = false
        this.closed = false
        this._p = null
        this._resolve = null
        this.fullyOpenedCalls = 0
    }
    fullyOpened() {
        this.fullyOpenedCalls++
        if (this.opened) return Promise.resolve(true)
        if (this.closed) return Promise.resolve(false)
        if (this._p) return this._p
        this._p = new Promise((resolve) => { this._resolve = resolve })
        return this._p
    }
    open() { this.opened = true; if (this._resolve) this._resolve(true); this._p = this._resolve = null }
    close() { this.closed = true; if (this._resolve) this._resolve(false); this._p = this._resolve = null }
}

class FakeMuxer {
    constructor() { this.channels = new Map() }
    channel(core, ch) { this.channels.set(core.discoveryKey.toString('hex'), ch); return ch }
    getLastChannel({ id }) { return this.channels.get(id.toString('hex')) || null }
}

class FakeTarget {
    constructor() { this.peers = []; this.discoveryKey = Buffer.alloc(32, 1); this.listeners = new Map() }
    on(n, fn) { this.listeners.set(n, fn) }
    off(n) { this.listeners.delete(n) }
}

let coreSeq = 2
function fakeCore() { return { discoveryKey: Buffer.alloc(32, coreSeq++ & 255), payload: Buffer.alloc(64 * 1024) } }

function loadCoupler(t, text) {
    const dir = tmpdir(t)
    writeCoupler(path.join(dir, 'node_modules', 'core-coupler'), text)
    fs.symlinkSync(SAFETY_CATCH, path.join(dir, 'node_modules', 'safety-catch'))
    return createRequire(path.join(dir, 'x.js'))('core-coupler')
}

function setup(t, text) {
    const CoreCoupler = loadCoupler(t, text)
    const target = new FakeTarget()
    const wakeups = []
    const coupler = new CoreCoupler(target, (stream, cores) => wakeups.push({ stream, cores }))
    const muxer = new FakeMuxer()
    const stream = { userData: muxer }
    muxer.channel(target, new FakeChannel())
    return { coupler, target, muxer, stream, wakeups }
}

const tick = () => new Promise((r) => setImmediate(r))
// the patch's timers are unref'd (they must never keep a process alive); a live app always has other handles
function keepAlive(t) {
    const hold = setInterval(() => {}, 1000)
    t.after(() => clearInterval(hold))
}

for (const label of ['upstream', 'patched']) {
    // identical decisions for channels that open or close (any time within the bound): same wakeups as upstream
    test(label + ': open/closed/missing channels give upstream decisions', async (t) => {
        const s = setup(t, label === 'upstream' ? ORIGINAL : PATCHED)
        const tch = s.muxer.getLastChannel({ id: s.target.discoveryKey })
        const open = fakeCore(); const closed = fakeCore(); const missing = fakeCore(); const later = fakeCore(); const laterClosed = fakeCore()
        for (const c of [open, closed, missing, later, laterClosed]) s.coupler.coupled.add(c)
        s.muxer.channel(open, new FakeChannel()).open()
        s.muxer.channel(closed, new FakeChannel()).close()
        const lch = s.muxer.channel(later, new FakeChannel())
        const lcch = s.muxer.channel(laterClosed, new FakeChannel())
        const p = s.coupler.update(s.stream)
        await tick()
        tch.open()
        await tick()
        lch.open()
        await tick()
        lcch.close()
        await p
        assert.equal(s.wakeups.length, 1)
        assert.deepEqual(s.wakeups[0].cores, [closed, missing, laterClosed])
    })

    test(label + ': target channel closed -> no wakeup', async (t) => {
        const s = setup(t, label === 'upstream' ? ORIGINAL : PATCHED)
        s.coupler.coupled.add(fakeCore())
        const p = s.coupler.update(s.stream)
        await tick()
        s.muxer.getLastChannel({ id: s.target.discoveryKey }).close()
        await p
        assert.equal(s.wakeups.length, 0)
    })
}

test('patched: half-open core channel -> wakeup after the bound; upstream never finishes', { timeout: 30000 }, async (t) => {
    for (const label of ['upstream', 'patched']) {
        const s = setup(t, label === 'upstream' ? ORIGINAL : PATCHED)
        s.muxer.getLastChannel({ id: s.target.discoveryKey }).open()
        const half = fakeCore()
        s.coupler.coupled.add(half)
        s.muxer.channel(half, new FakeChannel())
        let finished = false
        const started = Date.now()
        s.coupler.update(s.stream).then(() => { finished = true })
        await new Promise((r) => setTimeout(r, WAIT_MS + 500))
        if (label === 'upstream') {
            assert.equal(finished, false)
            assert.equal(s.wakeups.length, 0)
        } else {
            assert.equal(finished, true)
            assert.ok(Date.now() - started >= WAIT_MS)
            assert.equal(s.wakeups.length, 1)
            assert.deepEqual(s.wakeups[0].cores, [half])
        }
    }
})

test('patched: half-open target channel -> no wakeup after the bound (same as closed)', { timeout: 30000 }, async (t) => {
    const s = setup(t, PATCHED)
    s.coupler.coupled.add(fakeCore())
    let finished = false
    s.coupler.update(s.stream).then(() => { finished = true })
    await new Promise((r) => setTimeout(r, WAIT_MS + 500))
    assert.equal(finished, true)
    assert.equal(s.wakeups.length, 0)
})

test('patched: _onpeeradd and _couple are bounded too', { timeout: 30000 }, async (t) => {
    keepAlive(t)
    const s = setup(t, PATCHED)
    const half = fakeCore()
    const peer = { stream: s.stream, protomux: s.muxer }
    s.target.peers.push(peer)
    s.muxer.channel(half, new FakeChannel())
    s.coupler.add(half) // _couple
    const p = s.coupler._onpeeradd(peer)
    await p
    assert.equal(s.wakeups.length, 2)
    for (const w of s.wakeups) assert.deepEqual(w.cores, [half])
})

test('patched: many waits on one half-open channel use ONE fullyOpened() reaction; opening later answers all', async (t) => {
    const s = setup(t, PATCHED)
    s.muxer.getLastChannel({ id: s.target.discoveryKey }).open()
    const core = fakeCore()
    s.coupler.coupled.add(core)
    const ch = s.muxer.channel(core, new FakeChannel())
    const runs = Array.from({ length: 500 }, () => s.coupler.update(s.stream))
    await tick()
    assert.equal(ch.fullyOpenedCalls, 1)
    ch.open()
    await Promise.all(runs)
    assert.equal(s.wakeups.length, 0) // opened -> nothing to wake, as upstream
})

test('patched: a held core is released after the bound (GC); upstream keeps it', { timeout: 60000 }, async (t) => {
    if (typeof global.gc !== 'function') return t.skip('needs node --expose-gc')
    const refs = {}
    const keep = [] // the muxer keeps a half-open channel alive for the connection's lifetime
    for (const label of ['upstream', 'patched']) {
        const s = setup(t, label === 'upstream' ? ORIGINAL : PATCHED)
        keep.push(s)
        s.muxer.getLastChannel({ id: s.target.discoveryKey }).open()
        let core = fakeCore()
        refs[label] = new WeakRef(core)
        s.coupler.coupled.add(core)
        s.muxer.channel(core, new FakeChannel())
        s.coupler.update(s.stream)
        await tick()
        s.coupler.coupled.delete(core) // Autobase removes a closed writer core from the coupler
        core = null
    }
    await new Promise((r) => setTimeout(r, WAIT_MS + 500))
    for (const s of keep) s.wakeups.length = 0 // our fake wakeup callback stored the woken core
    for (let i = 0; i < 5; i++) { global.gc(); await tick() }
    assert.equal(refs.patched.deref(), undefined, 'patched build released the core')
    assert.notEqual(refs.upstream.deref(), undefined, 'upstream still holds the core (the leak)')
    assert.equal(keep.length, 2)
})

// ---- v2: closed sessions leave `coupled` (Autobase closes a writer's session without coupler.remove) ----

// a Hypercore session as far as CoreCoupler sees it: discoveryKey, `closed`, and a 'close' event when it closes
class FakeSession extends EventEmitter {
    constructor() {
        super()
        this.discoveryKey = Buffer.alloc(32, coreSeq++ & 255)
        this.closed = false
        this.payload = Buffer.alloc(64 * 1024)
    }
    close() {
        if (this.closed) return
        this.closed = true
        this.emit('close')
    }
}

const BUILDS = [['upstream', ORIGINAL], ['v1', PATCHED_V1], ['v2', PATCHED]]

test('closed session: v2 drops it from coupled when it closes; upstream and v1 keep it', async (t) => {
    for (const [label, text] of BUILDS) {
        const s = setup(t, text)
        const core = new FakeSession()
        s.coupler.add(core)
        assert.equal(s.coupler.coupled.size, 1, label)
        core.close()
        assert.equal(s.coupler.coupled.size, label === 'v2' ? 0 : 1, label)
        assert.equal(core.listenerCount('close'), 0, label + ': no listener left behind')
    }
})

test('v2: add() ignores a session that is already closed (upstream adds it)', async (t) => {
    for (const [label, text] of BUILDS) {
        const s = setup(t, text)
        const core = new FakeSession()
        core.close()
        s.coupler.add(core)
        assert.equal(s.coupler.coupled.size, label === 'v2' ? 0 : 1, label)
    }
})

test('v2: remove() and destroy() detach the close listener; add twice / re-add attaches exactly one', async (t) => {
    const s = setup(t, PATCHED)
    const a = new FakeSession()
    const b = new FakeSession()
    s.coupler.add(a)
    s.coupler.add(a)
    assert.equal(a.listenerCount('close'), 1)
    s.coupler.remove(a)
    assert.equal(a.listenerCount('close'), 0)
    assert.equal(s.coupler.coupled.size, 0)
    s.coupler.add(a)
    assert.equal(a.listenerCount('close'), 1)
    s.coupler.add(b)
    s.coupler.destroy()
    assert.equal(a.listenerCount('close'), 0)
    assert.equal(b.listenerCount('close'), 0)
    assert.equal(s.coupler.coupled.size, 2, 'destroy() leaves the Set as upstream does')
    a.close() // after destroy nothing reacts any more
    assert.equal(s.coupler.coupled.size, 2)
})

test('Autobase-like writer churn (close + reopen x200): upstream and v1 keep 200 closed sessions, v2 keeps none', async (t) => {
    for (const [label, text] of BUILDS) {
        const s = setup(t, text)
        let session = new FakeSession()
        s.coupler.add(session)
        for (let i = 0; i < 200; i++) {
            session.close() // Writer._close() -> core.close(), no coupler.remove()
            session = new FakeSession() // the reopened writer gets a new session
            s.coupler.add(session) // Writer._updateCoupling() -> coupler.add()
        }
        const closed = [...s.coupler.coupled].filter((c) => c.closed).length
        assert.equal(closed, label === 'v2' ? 0 : 200, label)
        assert.equal(s.coupler.coupled.size, label === 'v2' ? 1 : 201, label)
        assert.ok(s.coupler.coupled.has(session), label + ': the open session stays coupled')
    }
})

test('decisions for open sessions are unchanged; only a closed session stops triggering a wakeup', async (t) => {
    for (const [label, text] of BUILDS) {
        const s = setup(t, text)
        s.muxer.getLastChannel({ id: s.target.discoveryKey }).open()
        const open = new FakeSession()
        const missing = new FakeSession()
        const gone = new FakeSession()
        for (const c of [open, missing, gone]) s.coupler.add(c)
        s.muxer.channel(open, new FakeChannel()).open()
        gone.close() // its channel closed with it: upstream counts it as "peer lacks it"
        await s.coupler.update(s.stream)
        assert.equal(s.wakeups.length, 1, label)
        assert.deepEqual(s.wakeups[0].cores, label === 'v2' ? [missing] : [missing, gone], label)
    }
})

test('v2: no wakeup at all when the only core the peer lacks is a closed session (upstream wakes for it)', async (t) => {
    for (const [label, text] of BUILDS) {
        const s = setup(t, text)
        s.muxer.getLastChannel({ id: s.target.discoveryKey }).open()
        const open = new FakeSession()
        const gone = new FakeSession()
        s.coupler.add(open)
        s.coupler.add(gone)
        s.muxer.channel(open, new FakeChannel()).open()
        gone.close()
        await s.coupler.update(s.stream)
        assert.equal(s.wakeups.length, label === 'v2' ? 0 : 1, label)
    }
})

test('v2: a closed session is released (GC); upstream and v1 keep it in coupled', { timeout: 30000 }, async (t) => {
    if (typeof global.gc !== 'function') return t.skip('needs node --expose-gc')
    const refs = {}
    const keep = []
    for (const [label, text] of BUILDS) {
        const s = setup(t, text)
        keep.push(s)
        let core = new FakeSession()
        refs[label] = new WeakRef(core)
        s.coupler.add(core)
        core.close()
        core = null
    }
    for (let i = 0; i < 5; i++) { global.gc(); await tick() }
    assert.equal(refs.v2.deref(), undefined, 'v2 released the closed session')
    assert.notEqual(refs.upstream.deref(), undefined, 'upstream still holds it (the leak)')
    assert.notEqual(refs.v1.deref(), undefined, 'v1 still holds it (fix 1 alone does not cover this)')
    assert.equal(keep.length, 3)
})
