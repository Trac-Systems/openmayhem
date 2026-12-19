import { default as test } from 'brittle';

async function runHypercoreStallfixTests() {
    test.pause();
    await import('./status.test.js');
    await import('./verified-conflict.test.js');
    await import('./relay-sync.test.js');
    await import('./stallfix.test.js');
    await import('./closed-stream.test.js');
    await import('./remote-bitfield.test.js');
    await import('./wire-sync-backpressure.test.js');
    await import('./wire-range-backpressure.test.js');
    // the install-script tests need Node (fs, child processes)
    if (typeof Bare === 'undefined') await import('./apply.test.js');
    test.resume();
}

await runHypercoreStallfixTests();
