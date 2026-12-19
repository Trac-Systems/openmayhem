#!/usr/bin/env node
// OPENMAYHEM-COUPLERFIX: install-time core-coupler fix, run from postinstall (next to scripts/hypercore-stallfix).
//
// Why: core-coupler 2.0.0 (used by Autobase) awaits protomux `channel.fullyOpened()`, which never settles while a
// channel is half-open. Each such wait keeps a closed Hypercore session and its buffers alive until the connection
// closes (CrossDEX readers: hundreds of held sessions, ~150 MB/h growth). The patch bounds that wait to 10 s (v1) and
// drops a coupled session from the coupler when it closes (v2: Autobase never removes the sessions of writers it closes);
// see core-coupler-2.0.0.mjs. It only decides whether Autobase sends a wakeup announce (a hint). No wire-format change:
// patched and unpatched nodes interoperate.
//
// What this script does: finds every core-coupler copy this package loads (its own resolution plus the copies that
// autobase, corestore, trac-msb and trac-peer resolve from here, hoisted or nested), and for each copy:
//   - supported version, original hash    -> patches (each original text exactly once), checks the result hash,
//                                            writes atomically (tmp + rename);
//   - supported version, patched hash     -> "already patched" (idempotent; safe when trac-msb and trac-peer both run it);
//   - supported version, an EARLIER revision of this fix (listed in the patch set's `previous`, hash-exact)
//                                          -> undoes that revision, checks the original hash, applies this revision;
//   - supported version, any other content -> exit 1 with a clear message (nothing is written for that copy);
//   - unsupported version                  -> loud warning, no change.
// trac-msb and trac-peer must ship this folder byte-identical (same revision), or they refuse each other's result.
// Usage: node scripts/core-coupler-fix/apply.mjs [--check] [--quiet]
//   --check  only report; exit 1 if a supported copy is not patched.
import fs from 'node:fs'
import path from 'node:path'
import crypto from 'node:crypto'
import { fileURLToPath, pathToFileURL } from 'node:url'

const here = path.dirname(fileURLToPath(import.meta.url))
const PATCH_SETS = ['core-coupler-2.0.0.mjs']
const FOLLOW = ['autobase', 'corestore', 'trac-msb', 'trac-peer']
const MAX_DEPTH = 3
const MARKER = 'OPENMAYHEM-COUPLERFIX'

export async function loadPatchSets() {
    const sets = new Map()
    for (const name of PATCH_SETS) {
        const mod = await import(pathToFileURL(path.join(here, name)).href)
        sets.set(mod.default.version, mod.default)
    }
    return sets
}

export function sha256Hex(text) {
    return crypto.createHash('sha256').update(text).digest('hex')
}

function findPackageDir(name, fromDir) {
    let dir = fromDir
    for (;;) {
        const candidate = path.join(dir, 'node_modules', name)
        if (fs.existsSync(path.join(candidate, 'package.json'))) return fs.realpathSync(candidate)
        const parent = path.dirname(dir)
        if (parent === dir) return null
        dir = parent
    }
}

// Every core-coupler copy loaded from packageDir: bounded walk over FOLLOW packages, deduplicated by real path.
export function findCouplerCopies(packageDir) {
    const copies = new Map()
    const seen = new Set()
    let level = [fs.realpathSync(packageDir)]
    for (let depth = 0; depth <= MAX_DEPTH && level.length > 0; depth++) {
        const next = []
        for (const dir of level) {
            if (seen.has(dir)) continue
            seen.add(dir)
            const cc = findPackageDir('core-coupler', dir)
            if (cc !== null && !copies.has(cc)) copies.set(cc, path.relative(packageDir, dir) || '.')
            for (const name of FOLLOW) {
                const d = findPackageDir(name, dir)
                if (d !== null && !seen.has(d)) next.push(d)
            }
        }
        level = next
    }
    return [...copies.entries()].map(([dir, from]) => ({ dir, from }))
}

export function applyPatchSet(text, set) {
    let out = text
    for (const [original, replacement] of set.edits) {
        const parts = out.split(original)
        if (parts.length !== 2) {
            throw new Error('expected original text exactly once, found ' + (parts.length - 1) + ': ' + JSON.stringify(original.slice(0, 80)))
        }
        out = parts[0] + replacement + parts[1]
    }
    return out
}

// Reverse of applyPatchSet (tests and forensics): restores the original text from a patched file.
export function unapplyPatchSet(text, set) {
    let out = text
    for (let i = set.edits.length - 1; i >= 0; i--) {
        const [original, replacement] = set.edits[i]
        const parts = out.split(replacement)
        if (parts.length !== 2) throw new Error('expected patched text exactly once, found ' + (parts.length - 1))
        out = parts[0] + original + parts[1]
    }
    return out
}

export async function run({ packageDir, check = false, quiet = false, log = console.log, warn = console.error } = {}) {
    const sets = await loadPatchSets()
    const copies = findCouplerCopies(packageDir)
    const name = JSON.parse(fs.readFileSync(path.join(packageDir, 'package.json'), 'utf8')).name
    const tag = '[core-coupler-fix ' + name + ']'
    let failed = false

    if (copies.length === 0) warn(tag + ' WARNING: no core-coupler copy found from ' + packageDir + ' (nothing patched)')

    const results = []
    for (const copy of copies) {
        const { version } = JSON.parse(fs.readFileSync(path.join(copy.dir, 'package.json'), 'utf8'))
        const set = sets.get(version)
        const where = 'core-coupler ' + version + ' at ' + copy.dir + ' (via ' + copy.from + ')'
        if (!set) {
            warn(tag + ' WARNING: ' + where + ' is not a supported version (' + [...sets.keys()].join(', ') + '); NOT patched')
            results.push({ ...copy, version, supported: false, state: 'unsupported-version', sha256: null })
            continue
        }

        const file = path.join(copy.dir, set.file)
        // keep the inspected text: patching must not re-read the file, a parallel run may have replaced it meanwhile
        const text = fs.readFileSync(file, 'utf8')
        const hash = sha256Hex(text)
        const previous = (set.previous || []).find((p) => p.patchedSha256 === hash) || null
        let state = 'mismatch'
        if (hash === set.patchedSha256) state = 'patched'
        else if (hash === set.originalSha256) state = 'original'
        else if (previous !== null) state = 'previous-revision'
        else if (text.includes(MARKER)) state = 'other-couplerfix-revision'
        const result = { ...copy, version, file: set.file, supported: true, state, sha256: hash }
        if (previous !== null) result.previous = previous.label
        results.push(result)

        if (state === 'patched') {
            if (!quiet) log(tag + ' ' + where + ': already patched ' + set.label + ' (sha256 ' + hash + ')')
            continue
        }
        if (state !== 'original' && state !== 'previous-revision') {
            const other = state === 'other-couplerfix-revision' ? ', patched by a different core-coupler-fix revision' : ''
            warn(tag + ' ERROR: ' + where + ' has unexpected ' + set.file + ' content (sha256 ' + hash + other +
                '; expected original ' + set.originalSha256 + ' or patched ' + set.label + ' ' + set.patchedSha256 + '). Refusing to patch.')
            failed = true
            continue
        }
        if (check) {
            const has = previous !== null ? ' (has the earlier revision ' + previous.label + ')' : ''
            warn(tag + ' ' + where + ': NOT patched to ' + set.label + has)
            failed = true
            continue
        }

        let patched
        try {
            let original = text
            if (previous !== null) {
                original = unapplyPatchSet(text, previous)
                if (sha256Hex(original) !== set.originalSha256) throw new Error('undoing ' + previous.label + ' did not give the original')
            }
            patched = applyPatchSet(original, set)
            if (sha256Hex(patched) !== set.patchedSha256) throw new Error('patched result has an unexpected hash')
        } catch (err) {
            warn(tag + ' ERROR: ' + where + ': ' + err.message + '; nothing written')
            failed = true
            continue
        }
        // atomic: a parallel run (trac-msb and trac-peer postinstall) writes the same bytes, rename keeps one
        const tmp = file + '.couplerfix-' + process.pid + '.tmp'
        fs.writeFileSync(tmp, patched)
        fs.renameSync(tmp, file)
        result.state = 'patched'
        result.sha256 = set.patchedSha256
        const from = previous !== null ? ' (upgraded from ' + previous.label + ')' : ''
        log(tag + ' ' + where + ': PATCHED ' + set.label + from + ' (sha256 ' + set.patchedSha256 + ')')
    }
    return { ok: !failed, results }
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
    const args = process.argv.slice(2)
    const packageDir = path.resolve(here, '..', '..')
    run({ packageDir, check: args.includes('--check'), quiet: args.includes('--quiet') }).then(({ ok }) => {
        if (!ok) {
            console.error('[core-coupler-fix] FAILED: see the messages above.')
            process.exit(1)
        }
    }, (err) => {
        console.error('[core-coupler-fix] FAILED:', err && err.stack ? err.stack : err)
        process.exit(1)
    })
}
