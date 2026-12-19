// This runner is intentionally small (mirrors MSB's brittle runner style).
import test from 'brittle';

test.pause();
await import('./applyGuards.test.js');
await import('./baseContractProtocol.test.js');
await import('./contractExecuteQueue.test.js');
await import('./cliTx.test.js');
await import('./operations.test.js');
await import('./simFunds.test.js');
await import('./msbTxValidation.test.js');
await import('./walletNetworkConfig.test.js');
await import('./homeRouter.test.js');
await import('./pearCompat.test.js');
await import('./terminalRuntime.test.js');
await import('./readRecovery.test.js');
await import('./subnetStallWatch.test.js');
await import('./msbReadBounds.test.js');
await import('./updater.test.js');
await import('./reconnectAll.test.js');
await import('./hypercore/hypercore.test.js');
test.resume();
