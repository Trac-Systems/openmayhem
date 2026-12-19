import test from 'brittle';
import b4a from 'b4a';
import applyOperations from '../../../../../src/utils/protobuf/applyOperations.cjs';
import { safeDecodeApplyOperation } from '../../../../../src/utils/protobuf/operationHelpers.js';
import { BALANCE_FEE, BALANCE_ZERO, PERCENT_75, toBalance } from '../../../../../src/core/state/utils/balance.js';
import nodeEntryUtils from '../../../../../src/core/state/utils/nodeEntry.js';
import {
    buildTransferPayload,
    mutateTransferValidatorSignature,
    setupTransferScenario
} from './transferScenarioHelpers.js';

const { Operation } = applyOperations;

test('State.apply rejects an incomplete transfer and preserves the next signed transfer byte for byte', async t => {
    const context = await setupTransferScenario(t, { recipientHasEntry: false });
    const { validatorPeer, recipientPeer } = context.transferScenario;
    const amount = b4a.from('00000000000000000000000000010000', 'hex');
    const original = await buildTransferPayload(context, { amount });
    const incomplete = original.subarray(0, original.length - 1);
    const next = await buildTransferPayload(context, { amount });
    const rejectedId = safeDecodeApplyOperation(original).tro.tx.toString('hex');
    const nextTransfer = safeDecodeApplyOperation(next).tro;

    t.is(safeDecodeApplyOperation(incomplete), null, 'a missing signature byte causes a decode failure');
    t.alike(nextTransfer.am, amount, 'the decoded amount retains its two trailing zero bytes');

    await validatorPeer.base.append([incomplete, next]);
    await validatorPeer.base.update();
    await context.sync();

    const view = context.adminBootstrap.base.view;
    t.is(await view.get(rejectedId), null, 'the incomplete transfer is absent from the transaction history');
    t.alike((await view.get(nextTransfer.tx.toString('hex')))?.value, next, 'the complete transfer retains its signed bytes');
    const recipient = await view.get(recipientPeer.wallet.address);
    t.alike(nodeEntryUtils.decode(recipient?.value)?.balance, amount, 'the recipient received exactly one full transfer');
});

test('State.apply gives a decoder exception and a contract failure the same penalty and state root', async t => {
    const context = await setupTransferScenario(t);
    const { validatorPeer } = context.transferScenario;
    const reference = context.adminBootstrap;
    const view = validatorPeer.base.view;
    const before = nodeEntryUtils.decode((await view.get(validatorPeer.wallet.address)).value);
    const rejected = mutateTransferValidatorSignature(t, await buildTransferPayload(context));
    const accepted = await buildTransferPayload(context);
    const rejectedId = safeDecodeApplyOperation(rejected).tro.tx;
    const acceptedId = safeDecodeApplyOperation(accepted).tro.tx;

    // Both messages are well-formed protobuf. Only the local writer experiences a decoder exception.
    const decode = Operation.decode;
    let decoderErrors = 0;
    Operation.decode = function (bytes, ...args) {
        if (b4a.isBuffer(bytes) && b4a.equals(bytes, rejected)) {
            decoderErrors++;
            throw new RangeError('injected protobuf decoder failure');
        }
        return decode.call(this, bytes, ...args);
    };
    try {
        await validatorPeer.base.append([rejected, accepted]);
        await validatorPeer.base.update();
    } finally {
        Operation.decode = decode;
    }

    const localRoot = await view.core.treeHash();
    t.ok(decoderErrors > 0, 'the generated decoder threw on the writer');
    t.is(await view.get(rejectedId.toString('hex')), null, 'the rejected transfer is absent');
    t.alike((await view.get(acceptedId.toString('hex')))?.value, accepted, 'the next transfer in the batch was committed');
    const validator = nodeEntryUtils.decode((await view.get(validatorPeer.wallet.address)).value);
    const expectedBalance = toBalance(before.balance)
        .add(BALANCE_FEE.percentage(PERCENT_75))
        .add(toBalance(before.stakedBalance).sub(BALANCE_FEE));
    t.alike(validator.balance, expectedBalance.value, 'one valid transfer earns a reward and one failure costs one fee');
    t.alike(validator.stakedBalance, BALANCE_ZERO.value, 'the remaining stake was returned');
    t.is(validator.isWriter, false, 'the penalty removed the validator from the writer role');

    // The reference peer processes the same writer log using the real decoder and signature check.
    await context.sync();
    t.alike(await reference.base.view.core.treeHash(), localRoot, 'both paths produced the same complete application state');
});
