import test from 'brittle';
import Autobase from 'autobase';
import State from '../../src/core/state/State.js';
import { $TNK } from '../../src/core/state/utils/balance.js';
import { applyStateMessageFactory } from '../../src/messages/state/applyStateMessageFactory.js';
import { unsafeEncodeApplyOperation } from '../../src/utils/protobuf/operationHelpers.js';
import { sleep } from '../../src/utils/helpers.js';
import { createStores, createWallet } from '../helpers/autobaseTestHelpers.js';
import { overrideConfig } from '../helpers/config.js';

async function waitFor(description, check) {
    const deadline = Date.now() + 40_000;
    while (Date.now() < deadline) {
        if (await check()) return;
        await sleep(20);
    }
    throw new Error(`Timed out waiting for ${description}`);
}

async function prepareMembership(nodes) {
    const [admin, receiver, thirdIndexer] = nodes;
    const factory = admin.messages;
    async function appendAdmin(build) {
        const validity = await admin.state.getIndexerSequenceState();
        await admin.state.append(unsafeEncodeApplyOperation(await build(validity)));
    }
    async function agree(description, check) {
        let next = 0;
        await waitFor(description, async () => {
            await Promise.all(nodes.map(node => node.state.base.update()));
            if (await check()) return true;
            const heads = nodes.map(node => node.state.base.heads()
                .map(head => `${head.key.toString('hex')}:${head.length}`).sort().join(','));
            if (heads.every(value => value === heads[0])) {
                const node = nodes[next++ % nodes.length];
                if (node.state.isWritable()) await node.state.append(null);
            }
            return false;
        });
    }

    await appendAdmin(v => factory.buildCompleteAddAdminMessage(admin.wallet.address, admin.state.writingKey, v));
    await agree('admin registration', async () => (await Promise.all(nodes.map(n => n.state.getAdminEntry()))).every(Boolean));
    for (const node of nodes.slice(1)) {
        const address = node.wallet.address;
        await appendAdmin(v => factory.buildCompleteBalanceInitializationMessage(admin.wallet.address, address, $TNK(10n), v));
        await appendAdmin(v => factory.buildCompleteAppendWhitelistMessage(admin.wallet.address, address, v));
        await agree('whitelisting the writer', () => node.state.isAddressWhitelisted(address));
        const validity = await admin.state.getIndexerSequenceState();
        const { address: requester, rao } = await node.messages.buildPartialAddWriterMessage(
            address, node.state.writingKey, validity, 'buffer');
        await appendAdmin(() => factory.buildCompleteAddWriterMessage(requester, rao.tx, rao.txv, rao.iw, rao.in, rao.is));
        await agree('writer activation', () => node.state.isWritable());
        if (node === receiver || node === thirdIndexer) {
            await appendAdmin(v => factory.buildCompleteAddIndexerMessage(admin.wallet.address, address, v));
            await agree('signed indexer promotion', async () => node.state.isIndexer() &&
                (await Promise.all(nodes.map(peer => peer.state.getNodeEntry(address)))).every(entry => entry?.isIndexer));
        }
    }
}

async function buildTransfer(sender, recipient, validator) {
    const validity = await validator.state.getIndexerSequenceState();
    const { address, tro } = await sender.messages.buildPartialTransferOperationMessage(
        sender.wallet.address, recipient.wallet.address, $TNK(1n), validity, 'buffer');
    const complete = await validator.messages.buildCompleteTransferOperationMessage(
        address, tro.tx, tro.txv, tro.in, tro.to, tro.am, tro.is);
    return { hash: tro.tx.toString('hex'), payload: unsafeEncodeApplyOperation(complete) };
}

test('two indexers confirm successive writer transfers over one relay connection', async t => {
    const stores = await createStores(4, t);
    const config = overrideConfig({ bootstrap: await Autobase.getLocalKey(stores[0]), enableTxApplyLogs: false });
    const nodes = [];
    const streams = [];
    const errors = [];
    let reader;
    let relayFeed;
    try {
        for (const store of stores) {
            const wallet = await createWallet();
            const state = new State(store, wallet, config);
            const relay = nodes[0];
            const node = { store, state, wallet, messages: applyStateMessageFactory(wallet, config) };
            nodes.push(node);
            if (relay) {
                // All connections terminate at this relay, including during membership setup.
                const left = relay.store.replicate(true, { keyPair: relay.wallet });
                const right = store.replicate(false, { keyPair: wallet });
                node.link = [left, right];
                streams.push(left, right);
                for (const stream of node.link) stream.on('error', error => errors.push(error));
                left.pipe(right).pipe(left);
                await Promise.all([left.noiseStream.opened, right.noiseStream.opened]);
            }
            await state.ready();
            if (!relay) await state.append(null);
        }
        await prepareMembership(nodes);
        const [relay, receiver, offline, writer] = nodes;
        const indexers = [relay, receiver];
        t.is(relay.state.base.view.core.manifest.quorum, 2, 'two indexers must sign the view');
        t.absent(writer.state.isIndexer(), 'the writer is outside the signing quorum');

        // Close both ends so the remaining indexers must confirm with each other.
        const closed = offline.link.map(stream => new Promise(resolve => stream.once('close', resolve)));
        for (const stream of offline.link) stream.destroy();
        await Promise.all(closed);
        const feed = writer.state.base.local;
        reader = receiver.store.get({ key: feed.key, active: false });
        relayFeed = relay.store.get({ key: feed.key, active: false });
        await Promise.all([reader.ready(), relayFeed.ready()]);
        const prefix = await writer.state.append(null);
        await waitFor('both indexers have the writer prefix', async () =>
            await reader.has(prefix - 1) && await relayFeed.has(prefix - 1));
        const connection = receiver.link[1].noiseStream;
        t.is(reader.peers.length, 1, 'the relay is the only source for the receiver');
        t.is(reader.peers[0].stream, connection, 'the prefix arrived on the original connection');
        const sources = new Set([connection]);
        reader.on('peer-add', peer => sources.add(peer.stream));

        const hashes = new Set();
        let lengths = indexers.map(node => node.state.getSignedLength());
        for (let round = 1; round <= 2; round++) {
            const writerTransfer = await buildTransfer(receiver, offline, writer);
            const relayTransfer = await buildTransfer(writer, receiver, relay);
            const writerLength = await writer.state.append(writerTransfer.payload);
            const isWriterHead = head => head.length === writerLength && head.key.equals(feed.key);
            if (round === 1) {
                await waitFor('the relay sees the new writer head', async () => {
                    await relay.state.base.update();
                    return relay.state.base.heads().some(isWriterHead);
                });
            } else {
                await waitFor('the relay applies the next writer transfer', () => relay.state.get(writerTransfer.hash));
            }
            const relayLength = await relay.state.append(relayTransfer.payload);
            if (round === 1) {
                const entry = await relay.state.base.local.get(relayLength - 1);
                t.ok(entry.node.heads.some(isWriterHead), 'the relay entry depends on the new writer entry');
            }
            const block = await reader.get(writerLength - 1, { raw: true, timeout: 40_000 });
            t.alike(block, await feed.get(writerLength - 1, { raw: true, wait: false }), 'the relayed block matches the writer');
            for (const { hash, payload } of [writerTransfer, relayTransfer]) {
                hashes.add(hash);
                await waitFor(`both indexers to sign ${hash}`, async () =>
                    (await Promise.all(indexers.map(n => n.state.getSigned(hash)))).every(value => value?.equals(payload)));
            }
            const nextLengths = indexers.map(node => node.state.getSignedLength());
            t.ok(nextLengths.every((length, i) => length > lengths[i]), `both signed views advance in round ${round}`);
            lengths = nextLengths;
        }
        t.is(hashes.size, 4, 'four distinct transfers were confirmed');
        const roots = await Promise.all(indexers.map(n => n.state.base.view.core.treeHash(Math.min(...lengths))));
        t.alike(roots[0], roots[1], 'both indexers signed the same view at the common length');
        t.is(sources.size, 1, 'the original connection provided both rounds');
        t.is(reader.peers[0].stream, connection, 'the relay connection remains open');
        t.alike(errors, [], 'replication streams remained healthy');
    } finally {
        await Promise.all([reader?.close(), relayFeed?.close()]);
        for (const stream of streams) stream.destroy();
        await Promise.all(nodes.map(node => node.state.close()));
    }
});
