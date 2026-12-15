import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import test from 'node:test';
import b4a from 'b4a';
import sodium from 'sodium-universal';
import { blake3 } from '@tracsystems/blake3';
import { keccak256 } from 'ethereum-cryptography/keccak';
import { secp256k1 } from 'ethereum-cryptography/secp256k1';
import PeerWallet from 'trac-wallet';
import {
  CONTRACT_VERSION,
  adminContractTxDigest,
  providerPayoutBindingMessage,
  providerPayoutTargetBindingMessage,
} from '../contract/contract.js';
import { mayhemFeatureParticipant } from '../contract/protocol.js';
import MayhemFeature, {
  MAYHEM_RELAY_CHANNEL,
  MAYHEM_RELAY_MAX_MESSAGE_BYTES,
  participantFor,
  requestIdFor,
  serviceRequestIdFor,
  serviceSigningMessage,
  stripeConnectRelinkConsentMessage,
} from '../features/mayhem/index.js';
import {
  adminWriterDiagnostics,
  createServer,
  getMayhemStatus,
  getStatePrefix,
  loadPrivateInternalAuthSecret,
  requestProviderPayoutContext,
  resolvePrivateInternalAuthSecretPath,
  requestStripeCheckout,
  requestStripeConnect,
  submitMayhemFeature,
} from '../src/rpc.js';

const adminKey = 'aa'.repeat(32);
const providerKey = 'bb'.repeat(32);
const outsiderKey = 'cc'.repeat(32);
const otherKey = 'cc'.repeat(32);
const adminTxContext = Object.freeze({
  contract_version: CONTRACT_VERSION,
  msb_bootstrap: '22'.repeat(32),
  network_id: 918,
  subnet_bootstrap: '11'.repeat(32),
});

test('private Stripe auth secret loader uses Windows ACLs and rejects symlinks', () => {
  const secret = '11'.repeat(32);
  const pathModule = { resolve: (value) => `resolved:${value}` };
  const regularFs = {
    lstatSync: () => ({
      mode: 0o100666,
      isFile: () => true,
      isSymbolicLink: () => false,
    }),
    readFileSync: () => `${secret}\n`,
  };
  assert.equal(loadPrivateInternalAuthSecret({
    fsModule: regularFs,
    pathModule,
    secretPath: 'auth.secret',
    platform: 'win32',
  }), secret);
  assert.throws(() => loadPrivateInternalAuthSecret({
    fsModule: regularFs,
    pathModule,
    secretPath: 'auth.secret',
    platform: 'linux',
  }), /group\/world accessible/);
  assert.throws(() => loadPrivateInternalAuthSecret({
    fsModule: {
      ...regularFs,
      lstatSync: () => ({
        mode: 0o100600,
        isFile: () => true,
        isSymbolicLink: () => true,
      }),
    },
    pathModule,
    secretPath: 'auth.secret',
    platform: 'win32',
  }), /non-symlink/);
});

test('private Stripe auth secret path survives Pear without process.env', () => {
  const pathModule = {
    resolve: (...parts) => parts.join('/'),
  };
  assert.equal(resolvePrivateInternalAuthSecretPath({
    pathModule,
    flagPath: '/operator/secret',
    envPath: '/ignored/env-secret',
    peerStoresDirectory: '/ignored/stores',
  }), '/operator/secret');
  assert.equal(resolvePrivateInternalAuthSecretPath({
    pathModule,
    flagPath: '',
    envPath: '/operator/env-secret',
    peerStoresDirectory: '/ignored/stores',
  }), '/operator/env-secret');
  assert.equal(resolvePrivateInternalAuthSecretPath({
    pathModule,
    flagPath: undefined,
    envPath: undefined,
    peerStoresDirectory: '/mayhem/home/stores/',
  }), '/mayhem/home/stores//../paygate/internal-auth.secret');
});

const fakeSignature = (publicKey, message) => {
  const suffix = String(message).length.toString(16).padStart(4, '0');
  return `${publicKey}${suffix}`.padEnd(128, '0').slice(0, 128);
};

const signEthereumPersonalMessage = (privateKey, message) => {
  const body = b4a.from(message, 'utf8');
  const prefix = b4a.from(`\x19Ethereum Signed Message:\n${body.length}`, 'utf8');
  const signature = secp256k1.sign(
    keccak256(b4a.concat([prefix, body])),
    privateKey,
    { lowS: true }
  );
  const bytes = b4a.alloc(65);
  bytes.set(signature.toCompactRawBytes(), 0);
  bytes[64] = signature.recovery + 27;
  return `0x${b4a.toString(bytes, 'hex')}`;
};

const viewFor = (state) => ({
  async get(key) {
    return state.has(key) ? { value: state.get(key) } : null;
  },
});

const isPeerAck = (operation) =>
  operation === null || operation?.type === '_trac_peer_ack_v1';

const peerFor = (publicKey, { writable = false, bootstrap = '11'.repeat(32) } = {}) => {
  const state = new Map([['admin', adminKey]]);
  const appended = [];
  const flushes = [];
  const peer = {
    wallet: {
      publicKey,
      sign(message) {
        return fakeSignature(publicKey, message);
      },
      verify(signature, message, signer) {
        if (!b4a.isBuffer(signature) ||
            !b4a.isBuffer(message) ||
            !b4a.isBuffer(signer)) {
          return false;
        }
        return b4a.toString(signature, 'hex') === fakeSignature(
          b4a.toString(signer, 'hex'),
          message
        );
      },
    },
    base: {
      key: b4a.from(bootstrap, 'hex'),
      writable,
      view: viewFor(state),
      async append(op) {
        if (isPeerAck(op)) {
          flushes.push(true);
          return;
        }
        appended.push(op);
        const hash = op.value.dispatch.hash;
        state.set(`fr/${hash}`, {
          type: 'feature_result',
          status: 'applied',
          ok: true,
          result: { ok: true, op: op.value.dispatch.value.op },
        });
      },
    },
    config: {
      bootstrap: b4a.from(bootstrap, 'hex'),
    },
    msbClient: {
      bootstrapHex: adminTxContext.msb_bootstrap,
      networkId: adminTxContext.network_id,
    },
    protocol: {
      instance: {
        features: {},
        featMaxBytes: () => 4_096,
      },
    },
  };
  return { peer, state, appended, flushes };
};

const relayPayload = (from, message, signature = `signed:${from}`) => ({
  from,
  message,
  sig: signature,
});

const verifyRelayPayload = (payload, expectedKey) =>
  payload.from === expectedKey && payload.sig === `signed:${payload.from}`;

const connect = (leftPeer, leftFeature, rightPeer, rightFeature) => {
  leftPeer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      const payload = relayPayload(leftPeer.wallet.publicKey, message);
      queueMicrotask(() => rightFeature.handleSidechannelMessage(channel, payload));
      return true;
    },
  };
};

const consentValue = (sender = providerKey) => ({
  op: 'consent',
  sender,
  ver: 1,
  hash: 'rules-hash',
  sig: 'dd'.repeat(64),
});

const stripeCheckoutValue = (who = providerKey) => ({
  who,
  au: '1000000000000000000',
  success_url: 'https://stripe.com',
  cancel_url: 'https://stripe.com',
  presentation: 'auto',
  locale: 'en',
  idempotency_key: 'checkout-test-1',
  request_nonce: '34'.repeat(32),
});

const stripeConnectValue = (provider = providerKey) => ({
  provider,
  country: 'DE',
  request_nonce: '12'.repeat(32),
});

const stripeConnectAdoptValue = (provider = providerKey, overrides = {}) => ({
  provider,
  country: 'DE',
  request_nonce: '13'.repeat(32),
  consent_expires_at: Math.floor(Date.now() / 1_000) + 300,
  ...overrides,
});

const stripeConnectRelinkValue = (provider = providerKey, overrides = {}) => {
  const unsigned = {
    provider,
    source_provider: otherKey,
    account_id: 'acct_test_provider',
    context_revision: '78'.repeat(32),
    country: 'DE',
    request_nonce: '56'.repeat(32),
    consent_expires_at: Math.floor(Date.now() / 1_000) + 300,
    ...overrides,
  };
  return {
    ...unsigned,
    source_consent_signature: fakeSignature(
      unsigned.source_provider,
      stripeConnectRelinkConsentMessage(unsigned)
    ),
  };
};

const signedServiceValue = (signer, service, payload, transport = signer.wallet.publicKey) => {
  const actor = payload.who || payload.provider;
  const envelope = {
    actor,
    admin: adminKey,
    payload,
    signing_version: 1,
    transport,
  };
  return {
    ...envelope,
    signature: signer.wallet.sign(serviceSigningMessage(service, envelope)),
  };
};

const signedAdminTxValue = async (
  preparedCommand,
  { nonce = '56'.repeat(32), sim = false, context = adminTxContext } = {}
) => {
  const unsigned = {
    op: 'admin_contract_tx',
    prepared_command: preparedCommand,
    address: adminKey,
    context,
    nonce,
    sim,
  };
  const tx = await adminContractTxDigest(unsigned);
  return {
    ...unsigned,
    tx,
    signature: fakeSignature(adminKey, b4a.from(tx, 'hex')),
  };
};

for (const mode of [undefined, 'legacy']) {
  for (const apiMethod of ['generateTx', 'generateTxContext']) {
    test(`admin writer simulation uses ${mode ?? 'default UTF-8'} command bytes via ${apiMethod}`, async () => {
      const writer = peerFor(adminKey, { writable: true });
      if (mode !== undefined) writer.peer.config.txContentHash = mode;
      const calls = [];
      const contexts = [];
      const simulationTx = '34'.repeat(32);
      let generatedContext;
      writer.peer.protocol.instance.versionedTransactionObject = (value) => ({
        ...value,
        value: { ...value.value, contract_version: CONTRACT_VERSION },
      });
      writer.peer.protocol.instance.safeJsonStringify = JSON.stringify;
      writer.peer.protocol.instance.simulateTransaction = async (...args) => {
        calls.push(args);
        return { ok: true, op: 'setModelRef', ver: 2 };
      };
      writer.peer.protocol.instance.api = apiMethod === 'generateTx' ? {
        async generateTx(address, commandHash, nonce) {
          contexts.push({ address, commandHash, nonce });
          return simulationTx;
        },
      } : {
        async generateTxContext(commandHash, nonce) {
          contexts.push({ commandHash, nonce });
          generatedContext = { tx: simulationTx, ch: commandHash, nonce,
            txv: '31'.repeat(32), iw: '32'.repeat(32),
            bs: '33'.repeat(32), mbs: '35'.repeat(32) };
          return generatedContext;
        },
      };
      const feature = new MayhemFeature(writer.peer, {});
      const prepared = {
        type: 'setModelRef',
        value: {
          op: 'set_model_ref',
          model_id: 'workflow.image.modèle_東京🚀',
          model_class: 'workflow',
          rate_map: [{ unit: 'image', per_unit_au: '1', granularity: 1 }],
        },
      };
      const value = await signedAdminTxValue(prepared, { sim: true });

      const result = await feature.submit(`admin/contract-tx/${value.tx}`, value);

      assert.equal(result.ok, true);
      assert.equal(result.status, 'simulated');
      assert.equal(contexts.length, 1);
      if (apiMethod === 'generateTx') assert.equal(contexts[0].address, adminKey);
      const serialized = JSON.stringify(writer.peer.protocol.instance.versionedTransactionObject(prepared));
      const expectedHash = b4a.toString(await blake3(
        mode === 'legacy' ? serialized : b4a.from(serialized, 'utf8')
      ), 'hex');
      assert.equal(contexts[0].commandHash, expectedHash);
      assert.match(contexts[0].nonce, /^[0-9a-f]{64}$/);
      assert.deepEqual(calls, [[
        '0'.repeat(64),
        prepared,
        {
          ...(generatedContext ?? { tx: simulationTx, nonce: contexts[0].nonce, ch: expectedHash }),
          signature: fakeSignature(adminKey, b4a.from(simulationTx, 'hex')),
          address: adminKey,
        },
      ]]);
    });
  }
}

test('service signing message has one cross-runtime canonical form', () => {
  const payload = {
    provider: providerKey,
    request_nonce: '12'.repeat(32),
  };
  assert.equal(
    serviceSigningMessage('stripe_connect_status', {
      actor: providerKey,
      admin: adminKey,
      payload,
      transport: otherKey,
    }),
    `{"actor":"${providerKey}","admin":"${adminKey}","domain":"mayhem-service-request","payload":{"provider":"${providerKey}","request_nonce":"${'12'.repeat(32)}"},"service":"stripe_connect_status","signing_version":1,"transport":"${otherKey}"}`
  );
});

test('Stripe relink source consent has one cross-runtime canonical form', () => {
  assert.equal(
    stripeConnectRelinkConsentMessage({
      provider: providerKey,
      source_provider: otherKey,
      account_id: 'acct_test_provider',
      context_revision: '78'.repeat(32),
      country: 'DE',
      request_nonce: '56'.repeat(32),
      consent_expires_at: 1_900_000_000,
    }),
    `{"account_id":"acct_test_provider","consent_expires_at":1900000000,"context_revision":"${'78'.repeat(32)}","country":"DE","domain":"mayhem-stripe-connect-relink-consent-v1","request_nonce":"${'56'.repeat(32)}","signing_version":1,"source_provider":"${otherKey}","target_provider":"${providerKey}"}`
  );
});

test('service signing message has one cross-runtime Ed25519 signature', () => {
  const seed = b4a.alloc(32, 1);
  const publicKey = b4a.alloc(sodium.crypto_sign_PUBLICKEYBYTES);
  const secretKey = b4a.alloc(sodium.crypto_sign_SECRETKEYBYTES);
  sodium.crypto_sign_seed_keypair(publicKey, secretKey, seed);
  const actor = b4a.toString(publicKey, 'hex');
  assert.equal(actor, '8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c');
  const message = serviceSigningMessage('stripe_connect_status', {
    actor,
    admin: adminKey,
    payload: { provider: actor, request_nonce: '12'.repeat(32) },
    transport: otherKey,
  });
  const signature = b4a.alloc(sodium.crypto_sign_BYTES);
  sodium.crypto_sign_detached(signature, b4a.from(message), secretKey);
  assert.equal(
    b4a.toString(signature, 'hex'),
    '75532c9727d07be74033c992d1ef38cda19553e4250a6d40d91f267c072f202361fd5860615bc731e271e048a612b4996eb60eefca8ccd2abce1057c1ce68e0b'
  );
});

test('read-only participant relays a signed feature to the sole admin writer', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, { timeoutMs: 1_000, retryMs: 100 });
  const writerFeature = new MayhemFeature(writer.peer, { timeoutMs: 1_000, retryMs: 100 });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const key = `consent/${providerKey}/1/rules-hash`;
  const value = consentValue();
  const server = createServer(participant.peer);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const address = server.address();
  let result;
  try {
    const response = await fetch(`http://127.0.0.1:${address.port}/v1/contract/feature`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ feature: 'mayhem', key, value }),
    });
    assert.equal(response.status, 200);
    result = await response.json();
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }

  assert.equal(result.ok, true);
  assert.equal(result.relayed, true);
  assert.equal(writer.appended.length, 1);
  assert.equal(writer.flushes.length, 0);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended[0].value.dispatch.address, adminKey);
  assert.equal(writer.appended[0].value.dispatch.contract_version, CONTRACT_VERSION);
  assert.deepEqual(writer.appended[0].value.dispatch.value, value);
  assert.notEqual(writer.appended[0].value.dispatch.nonce, requestIdFor('mayhem', key, value));
  assert.match(writer.appended[0].value.dispatch.nonce, /^[0-9a-f]{64}$/);
});

test('admin writer deduplicates a retried relay request by deterministic request id', async () => {
  const writer = peerFor(adminKey, { writable: true });
  const writerFeature = new MayhemFeature(writer.peer, {});
  writerFeature.key = 'mayhem';
  writer.peer.sidechannel = {
    started: true,
    verifyPayload: () => true,
    broadcast: () => true,
  };
  const key = `consent/${providerKey}/1/rules-hash`;
  const value = consentValue();
  const requestId = requestIdFor('mayhem', key, value);
  const payload = {
    from: providerKey,
    sig: `signed:${providerKey}`,
    message: {
      control: 'mayhem_feature_request',
      version: 1,
      request_id: requestId,
      feature: 'mayhem',
      key,
      value,
    },
  };

  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);
  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);

  assert.equal(writer.appended.length, 1);
});

test('canonical feature result does not require a synthetic Autobase ACK append', async () => {
  const writer = peerFor(adminKey, { writable: true });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultTimeoutMs: 100,
    resultPollMs: 1,
  });
  writerFeature.key = 'mayhem';
  writer.peer.base.append = async (operation) => {
    if (isPeerAck(operation)) throw new Error('synthetic ACK append must not run');
    writer.appended.push(operation);
    const hash = operation.value.dispatch.hash;
    writer.state.set(`fr/${hash}`, {
      type: 'feature_result',
      status: 'applied',
      ok: true,
      result: { ok: true, op: operation.value.dispatch.value.op },
    });
  };

  const result = await Promise.race([
    writerFeature.submit(
      `consent/${providerKey}/1/rules-hash`,
      consentValue()
    ),
    new Promise((_, reject) => setTimeout(
      () => reject(new Error('canonical result remained blocked after feature append')),
      250
    )),
  ]);

  assert.equal(result.ok, true);
  assert.equal(result.status, 'applied');
  assert.equal(writer.appended.length, 1);
});

test('provider receipt relay derives authority from the signed receipt and deduplicates exact retry', async () => {
  const writer = peerFor(adminKey, { writable: true });
  const writerFeature = new MayhemFeature(writer.peer, {});
  writerFeature.key = 'mayhem';
  writer.peer.sidechannel = {
    started: true,
    verifyPayload: () => true,
    broadcast: () => true,
  };
  const key = `receipt/submit/1/${'12'.repeat(32)}/0/1/${'13'.repeat(32)}`;
  const value = {
    op: 'record_usage_receipt',
    contract_version: CONTRACT_VERSION,
    epoch: 1,
    payout_revision: '14'.repeat(32),
    receipt: {
      body: {
        provider: providerKey,
        locked_rate_map: [
          {
            unit: 'input_token',
            per_unit_au: '1',
            granularity: 1_000,
          },
        ],
      },
      enclave_sig: '15'.repeat(64),
      enclave_pubkey: '16'.repeat(32),
      user_sig: '17'.repeat(64),
    },
    provider_sig: '18'.repeat(64),
  };
  assert.equal(participantFor(value), providerKey);
  assert.equal(participantFor({
    ...value,
    receipt: { ...value.receipt, body: { ...value.receipt.body, provider: null } },
  }), null);
  const requestId = requestIdFor('mayhem', key, value);
  const payload = {
    from: providerKey,
    sig: `signed:${providerKey}`,
    message: {
      control: 'mayhem_feature_request',
      version: 1,
      request_id: requestId,
      feature: 'mayhem',
      key,
      value,
    },
  };

  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);
  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);

  assert.equal(writer.appended.length, 1);
  assert.equal(writer.appended[0].value.dispatch.address, adminKey);
  assert.deepEqual(writer.appended[0].value.dispatch.value, value);
  assert.equal(
    JSON.stringify(writer.appended[0].value.dispatch.value.receipt.body.locked_rate_map),
    JSON.stringify(value.receipt.body.locked_rate_map),
    'signed nested object key order must survive the relay unchanged'
  );
});

test('reservation close relay authority is provider-only', () => {
  const value = {
    op: 'close_usage_reservation',
    provider: providerKey,
    user: outsiderKey,
    actor: providerKey,
    actor_role: 'provider',
  };
  assert.equal(participantFor(value), providerKey);
  assert.equal(mayhemFeatureParticipant(value), providerKey);

  const buyerClose = {
    ...value,
    actor: outsiderKey,
    actor_role: 'user',
  };
  assert.equal(participantFor(buyerClose), null);
  assert.equal(mayhemFeatureParticipant(buyerClose), null);

  const buyerExpiry = {
    ...buyerClose,
    op: 'expire_usage_reservation',
  };
  assert.equal(participantFor(buyerExpiry), outsiderKey);
  assert.equal(mayhemFeatureParticipant(buyerExpiry), outsiderKey);
  assert.equal(participantFor({
    ...buyerExpiry,
    actor: providerKey,
    actor_role: 'provider',
  }), null);
  assert.equal(mayhemFeatureParticipant({
    ...buyerExpiry,
    actor: providerKey,
    actor_role: 'provider',
  }), null);
});

test('admin writer rejects an oversized feature before append instead of stalling', async () => {
  const writer = peerFor(adminKey, { writable: true });
  const writerFeature = new MayhemFeature(writer.peer, {});
  writerFeature.key = 'mayhem';
  writer.peer.protocol.instance.features.mayhem = writerFeature;

  const result = await writerFeature.submit(
    `admin/contract-tx/${'11'.repeat(32)}`,
    { op: 'oversized', padding: 'x'.repeat(4_096) }
  );

  assert.equal(result.ok, false);
  assert.equal(result.accepted, false);
  assert.equal(result.status, 'rejected');
  assert.match(result.message, /exceeding the protocol limit 4096/);
  assert.equal(writer.appended.length, 0);
  assert.equal(writer.flushes.length, 0);
});

test('admin writer returns a bounded rejection when Autobase append exceeds Hypercore block size', async () => {
  const writer = peerFor(adminKey, { writable: true });
  writer.peer.protocol.instance.featMaxBytes = () => 64_000;
  writer.peer.base.append = async () => {
    const error = new Error('Appended block exceeds the maximum suggested block size');
    error.name = 'HypercoreError';
    error.code = 'BAD_ARGUMENT';
    throw error;
  };
  const writerFeature = new MayhemFeature(writer.peer, {});
  writerFeature.key = 'mayhem';

  const result = await writerFeature.submit(
    `receipt/submit/1/${'11'.repeat(32)}/0/1/${'22'.repeat(32)}`,
    { op: 'record_usage_receipt', receipt: { body: { provider: providerKey } } }
  );

  assert.equal(result.ok, false);
  assert.equal(result.accepted, false);
  assert.equal(result.status, 'rejected');
  assert.match(result.message, /encoded Autobase block/);
  assert.match(result.message, /json_bytes=/);
});

test('Mayhem feature limit admits a canonical payload above the Intercom core default', async () => {
  const writer = peerFor(adminKey, { writable: true });
  writer.peer.protocol.instance.featMaxBytes = () => 64_000;
  const writerFeature = new MayhemFeature(writer.peer, {});
  writerFeature.key = 'mayhem';

  const result = await writerFeature.submit(
    `admin/contract-tx/${'11'.repeat(32)}`,
    { op: 'large_admin_payload', padding: 'x'.repeat(5_000) }
  );

  assert.equal(result.ok, true);
  assert.equal(writer.appended.length, 1);
  assert.equal(writer.flushes.length, 0);
});

test('admin writer bounds concurrent remote relay work and returns retryable busy', async () => {
  const writer = peerFor(adminKey, { writable: true });
  const replies = [];
  const writerFeature = new MayhemFeature(writer.peer, { processedInFlightMax: 1 });
  writerFeature.key = 'mayhem';
  writerFeature.processed.set('already-running', {
    at: Date.now(),
    pending: true,
    promise: new Promise(() => {}),
  });
  writer.peer.sidechannel = {
    started: true,
    verifyPayload: () => true,
    broadcast(_channel, message) {
      replies.push(message);
      return true;
    },
  };
  const key = `consent/${providerKey}/1/rules-hash`;
  const value = consentValue();
  const payload = {
    from: providerKey,
    sig: `signed:${providerKey}`,
    message: {
      control: 'mayhem_feature_request',
      version: 1,
      request_id: requestIdFor('mayhem', key, value),
      feature: 'mayhem',
      key,
      value,
    },
  };

  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);

  assert.equal(writer.appended.length, 0);
  assert.equal(replies.length, 1);
  assert.equal(replies[0].response.status, 'rejected');
  assert.match(replies[0].response.message, /busy/);
});

test('admin writer can retry a transient rejection under a fresh feature hash', async () => {
  const writer = peerFor(adminKey, { writable: true });
  writer.peer.wallet.sign = (message) =>
    createHash('sha512').update(String(message)).digest('hex');
  const replies = [];
  let rejectNext = true;
  writer.peer.base.append = async (op) => {
    if (isPeerAck(op)) {
      writer.flushes.push(true);
      return;
    }
    writer.appended.push(op);
    const hash = op.value.dispatch.hash;
    if (rejectNext) {
      rejectNext = false;
      writer.state.set(`fr/${hash}`, {
        type: 'feature_result',
        status: 'rejected',
        ok: false,
        result: null,
        error: { message: 'Consent required for rules version 1.' },
      });
    } else {
      writer.state.set(`fr/${hash}`, {
        type: 'feature_result',
        status: 'applied',
        ok: true,
        result: { ok: true, op: op.value.dispatch.value.op },
      });
    }
  };
  const writerFeature = new MayhemFeature(writer.peer, {});
  writerFeature.key = 'mayhem';
  writer.peer.sidechannel = {
    started: true,
    verifyPayload: verifyRelayPayload,
    broadcast(_channel, message) {
      replies.push(message);
      return true;
    },
  };

  const key = `consent/${providerKey}/1/rules-hash`;
  const value = consentValue();
  const requestId = requestIdFor('mayhem', key, value);
  const payload = relayPayload(providerKey, {
    control: 'mayhem_feature_request',
    version: 1,
    request_id: requestId,
    feature: 'mayhem',
    key,
    value,
  });

  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);
  assert.equal(replies.length, 1);
  assert.equal(replies[0].response.ok, false);
  assert.match(replies[0].response.message, /Consent required/);
  await writerFeature.handleSidechannelMessage(
    MAYHEM_RELAY_CHANNEL,
    relayPayload(providerKey, {
      control: 'mayhem_feature_result_ack',
      version: 1,
      request_id: requestId,
      result_digest: replies[0].result_digest,
      to: adminKey,
    })
  );
  assert.equal(writerFeature.processed.has(requestId), false);
  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);

  assert.equal(writer.appended.length, 2);
  assert.equal(writer.flushes.length, 0);
  assert.notEqual(
    writer.appended[0].value.dispatch.hash,
    writer.appended[1].value.dispatch.hash
  );
  assert.equal(replies.length, 2);
  assert.equal(replies[1].response.ok, true);
});

test('lost rejection result is replayed until ACK, then evicted', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  writer.peer.base.append = async (op) => {
    if (isPeerAck(op)) {
      writer.flushes.push(true);
      return;
    }
    writer.appended.push(op);
    const hash = op.value.dispatch.hash;
    writer.state.set(`fr/${hash}`, {
      type: 'feature_result',
      status: 'rejected',
      ok: false,
      result: null,
      error: { message: 'Receipt rejected for focused retry proof.' },
    });
  };
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 5,
  });
  const writerFeature = new MayhemFeature(writer.peer, {});
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  let resultBroadcasts = 0;
  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      queueMicrotask(() => writerFeature.handleSidechannelMessage(
        channel,
        relayPayload(providerKey, message)
      ));
      return true;
    },
  };
  writer.peer.sidechannel = {
    started: true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      resultBroadcasts += 1;
      if (resultBroadcasts > 1) {
        queueMicrotask(() => participantFeature.handleSidechannelMessage(
          channel,
          relayPayload(adminKey, message)
        ));
      }
      return true;
    },
  };

  const key = `consent/${providerKey}/1/rules-hash`;
  const value = consentValue();
  const requestId = requestIdFor('mayhem', key, value);
  const result = await participantFeature.relay(key, value);
  const cached = writerFeature.processed.get(requestId);

  assert.equal(result.ok, false);
  assert.match(result.message, /focused retry proof/);
  assert.equal(writer.appended.length, 1);
  assert.equal(writer.flushes.length, 0);
  assert.ok(resultBroadcasts >= 2);
  if (cached) assert.equal(cached.pending, false);
  assert.equal(writerFeature.processed.has(requestId), false);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('feature result polling remains finite when zero is configured', () => {
  const writer = peerFor(adminKey, { writable: true });
  const feature = new MayhemFeature(writer.peer, { resultTimeoutMs: 0 });

  assert.equal(feature.resultTimeoutMs, 15_000);
});

test('admin writer returns a bounded relay error when an accepted feature never applies', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  writer.peer.base.append = async (operation) => {
    if (isPeerAck(operation)) {
      writer.flushes.push(true);
      return;
    }
    writer.appended.push(operation);
  };
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 5,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultTimeoutMs: 5,
    resultWaitMaxMs: 20,
    resultPollMs: 1,
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const result = await participantFeature.relay(
    `consent/${providerKey}/1/rules-hash`,
    consentValue()
  );

  assert.equal(result.ok, false);
  assert.equal(result.accepted, true);
  assert.equal(result.status, 'pending');
  assert.equal(result.phase, 'admin_ack');
  assert.equal(result.relayed, true);
  assert.match(result.message, /no canonical result appeared before the relay result budget/);
  assert.equal(writer.appended.length, 1);
  assert.equal(writer.flushes.length, 0);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('relay rejects admin operations before network send', async () => {
  const participant = peerFor(providerKey);
  const feature = new MayhemFeature(participant.peer, {});
  feature.key = 'mayhem';
  let broadcasts = 0;
  participant.peer.sidechannel = {
    started: true,
    broadcast() {
      broadcasts += 1;
      return true;
    },
  };

  await assert.rejects(
    feature.relay('rate/tnk/1', { op: 'rate_oracle', at: 1 }),
    /Invalid relayed feature operation/
  );
  assert.equal(broadcasts, 0);
});

test('participant retries through the direct admin relay channel until acknowledged', async () => {
  const participant = peerFor(providerKey);
  const events = [];
  participant.peer.sidechannel = {
    started: true,
    async connectDirectPeer(remote, channel, waitMs) {
      events.push(['connect', remote, channel, waitMs]);
      return true;
    },
    broadcast() {
      events.push(['broadcast']);
      return false;
    },
  };
  const feature = new MayhemFeature(participant.peer, { timeoutMs: 25, retryMs: 5 });
  feature.key = 'mayhem';

  const result = await feature.relay(`consent/${providerKey}/1/rules-hash`, consentValue());

  assert.equal(result.ok, false);
  assert.ok(events.length >= 4);
  for (let index = 0; index < events.length; index += 2) {
    assert.deepEqual(events[index], ['connect', adminKey, MAYHEM_RELAY_CHANNEL, 25]);
    assert.deepEqual(events[index + 1], ['broadcast']);
  }
});

test('participant does not broadcast when the canonical admin channel is unavailable', async () => {
  const participant = peerFor(providerKey);
  let broadcasts = 0;
  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => false,
    directConnectFailure: () => ({ phase: 'protocol_incompatible' }),
    broadcast() {
      broadcasts += 1;
      return true;
    },
  };
  const feature = new MayhemFeature(participant.peer, { timeoutMs: 10 });
  feature.key = 'mayhem';

  const result = await feature.relay(
    `consent/${providerKey}/1/rules-hash`,
    consentValue()
  );

  assert.equal(result.ok, false);
  assert.match(result.message, /direct channel to the canonical admin/);
  assert.equal(result.phase, 'protocol_incompatible');
  assert.equal(broadcasts, 0);
});

test('participant relay has no implicit wall-clock deadline and stops cleanly', async () => {
  const participant = peerFor(providerKey);
  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => false,
    broadcast: () => false,
  };
  const feature = new MayhemFeature(participant.peer, { retryMs: 5 });
  feature.key = 'mayhem';
  const relaying = feature.relay(
    `consent/${providerKey}/1/rules-hash`,
    consentValue()
  );

  const state = await Promise.race([
    relaying.then(() => 'settled'),
    new Promise((resolve) => setTimeout(() => resolve('pending'), 30)),
  ]);
  assert.equal(state, 'pending');

  await feature.stop();
  const result = await relaying;
  assert.equal(result.ok, false);
  assert.match(result.message, /relay stopped/);
});

test('participant reconnects the direct admin channel while a relay is pending', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 10,
  });
  const writerFeature = new MayhemFeature(writer.peer, { timeoutMs: 500, retryMs: 10 });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';

  let connectAttempts = 0;
  participant.peer.sidechannel = {
    started: true,
    async connectDirectPeer() {
      connectAttempts += 1;
      return connectAttempts >= 2;
    },
    verifyPayload(payload, expectedKey) {
      return payload.from === expectedKey && payload.sig === `signed:${payload.from}`;
    },
    broadcast(channel, message) {
      const payload = {
        from: providerKey,
        message,
        sig: `signed:${providerKey}`,
      };
      queueMicrotask(() => writerFeature.handleSidechannelMessage(channel, payload));
      return true;
    },
  };
  writer.peer.sidechannel = {
    started: true,
    verifyPayload(payload, expectedKey) {
      return payload.from === expectedKey && payload.sig === `signed:${payload.from}`;
    },
    broadcast(channel, message) {
      const payload = {
        from: adminKey,
        message,
        sig: `signed:${adminKey}`,
      };
      queueMicrotask(() => participantFeature.handleSidechannelMessage(channel, payload));
      return true;
    },
  };

  const key = `consent/${providerKey}/1/rules-hash`;
  const result = await participantFeature.relay(key, consentValue());

  assert.equal(result.ok, true);
  assert.ok(connectAttempts >= 2);
  assert.equal(writer.appended.length, 1);
});

test('feature relay collapses in-flight duplicates and retries one cached result until ACK', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 1_000,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 5,
    resultRetryMax: 4,
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';

  let releaseApply;
  const applyGate = new Promise((resolve) => {
    releaseApply = resolve;
  });
  let markAppendStarted;
  const appendStarted = new Promise((resolve) => {
    markAppendStarted = resolve;
  });
  writer.peer.base.append = async (operation) => {
    if (isPeerAck(operation)) {
      writer.flushes.push(true);
      return;
    }
    writer.appended.push(operation);
    markAppendStarted();
    await applyGate;
    writer.state.set(`fr/${operation.value.dispatch.hash}`, {
      type: 'feature_result',
      status: 'applied',
      ok: true,
      result: { ok: true, op: operation.value.dispatch.value.op },
    });
  };

  let requestMessage = null;
  let requestBroadcasts = 0;
  let resultBroadcasts = 0;
  let acknowledgements = 0;
  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control === 'mayhem_feature_request') {
        requestBroadcasts += 1;
        requestMessage = message;
        queueMicrotask(() => writerFeature.handleSidechannelMessage(
          channel,
          relayPayload(providerKey, message)
        ));
      } else if (message.control === 'mayhem_feature_result_ack') {
        acknowledgements += 1;
        queueMicrotask(() => writerFeature.handleSidechannelMessage(
          channel,
          relayPayload(providerKey, message)
        ));
      }
      return true;
    },
  };
  writer.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control !== 'mayhem_feature_result') return true;
      resultBroadcasts += 1;
      if (resultBroadcasts > 1) {
        queueMicrotask(() => participantFeature.handleSidechannelMessage(
          channel,
          relayPayload(adminKey, message)
        ));
      }
      return true;
    },
  };

  const key = `consent/${providerKey}/1/rules-hash`;
  const relayed = participantFeature.relay(key, consentValue());
  await appendStarted;
  const duplicates = Array.from({ length: 11 }, () =>
    writerFeature.handleSidechannelMessage(
      MAYHEM_RELAY_CHANNEL,
      relayPayload(providerKey, requestMessage)
    )
  );
  releaseApply();

  const result = await relayed;
  await Promise.all(duplicates);
  await new Promise((resolve) => setTimeout(resolve, 30));

  assert.equal(result.ok, true);
  assert.equal(writer.appended.length, 1);
  assert.equal(resultBroadcasts, 2);
  assert.equal(acknowledgements, 1);
  assert.equal(writerFeature.processed.values().next().value.acked, true);
  const requestsBeforeCachedRetry = requestBroadcasts;
  assert.deepEqual(await participantFeature.relay(key, consentValue()), result);
  assert.equal(requestBroadcasts, requestsBeforeCachedRetry);
  await participantFeature.stop();
  await writerFeature.stop();
});

for (const timing of ['in-flight', 'after-first-ack']) {
  test(`feature relay acknowledges both receipt transports ${timing} with one application`, async () => {
    const writer = peerFor(adminKey, { writable: true });
    const writerFeature = new MayhemFeature(writer.peer, {
      resultRetryMs: 5,
      resultRetryMax: 4,
    });
    writerFeature.key = 'mayhem';
    const participants = [providerKey, otherKey].map((key) => {
      const participant = peerFor(key);
      const feature = new MayhemFeature(participant.peer, { timeoutMs: 500, retryMs: 1_000 });
      feature.key = 'mayhem';
      connect(participant.peer, feature, writer.peer, writerFeature);
      return { key, feature };
    });
    const deliveries = new Map();
    writer.peer.sidechannel = {
      started: true,
      connectDirectPeer: async () => true,
      verifyPayload: verifyRelayPayload,
      broadcast(channel, message) {
        if (message.control !== 'mayhem_feature_result') return true;
        deliveries.set(message.to, (deliveries.get(message.to) ?? 0) + 1);
        // Losing the buyer's first result must not be hidden by the provider ACK.
        if (message.to === otherKey && deliveries.get(otherKey) === 1) return true;
        for (const participant of participants) {
          queueMicrotask(() => participant.feature.handleSidechannelMessage(
            channel, relayPayload(adminKey, message)
          ));
        }
        return true;
      },
    };
    let releaseApply;
    const applyGate = new Promise((resolve) => { releaseApply = resolve; });
    let markApplyStarted;
    const applyStarted = new Promise((resolve) => { markApplyStarted = resolve; });
    const append = writer.peer.base.append;
    writer.peer.base.append = async (operation) => {
      markApplyStarted();
      await applyGate;
      return append(operation);
    };
    const key = 'receipt/submit/shared-provider-and-buyer';
    const value = {
      op: 'record_usage_receipt',
      receipt: { body: { provider: providerKey } },
      provider_sig: '11'.repeat(64),
    };
    const providerResult = participants[0].feature.relay(key, value);
    await applyStarted;
    let buyerResult;
    if (timing === 'in-flight') {
      buyerResult = participants[1].feature.relay(key, value);
      await new Promise((resolve) => setTimeout(resolve, 0));
      releaseApply();
    } else {
      releaseApply();
      assert.equal((await providerResult).ok, true);
      await new Promise((resolve) => setTimeout(resolve, 0));
      buyerResult = participants[1].feature.relay(key, value);
    }
    const results = await Promise.all([providerResult, buyerResult]);
    await new Promise((resolve) => setTimeout(resolve, 20));
    try {
      assert.deepEqual(results.map((result) => result.ok), [true, true]);
      assert.equal(results[0].request_id, results[1].request_id);
      assert.equal(writer.appended.length, 1);
      assert.equal(deliveries.get(providerKey), 1);
      assert.equal(deliveries.get(otherKey), 2);
      const cached = writerFeature.processed.get(results[0].request_id);
      assert.equal(cached.acked, true);
      assert.equal(cached.otherTransports.get(otherKey).acked, true);
      assert.equal(cached.otherTransports.get(otherKey).resultTimer, null);
    } finally {
      await Promise.all(participants.map(({ feature }) => feature.stop()));
      await writerFeature.stop();
    }
  });
}

test('feature relay retryable failure does not wait for an offline co-sender ACK', async () => {
  const writer = peerFor(adminKey, { writable: true });
  const feature = new MayhemFeature(writer.peer, { resultRetryMs: 1_000 });
  feature.key = 'mayhem';
  writer.peer.sidechannel = {
    started: true,
    verifyPayload: verifyRelayPayload,
    broadcast: () => true,
  };
  let finishFirst;
  const first = new Promise((resolve) => { finishFirst = resolve; });
  let calls = 0;
  feature._applyRelayed = async () => {
    calls += 1;
    return calls === 1 ? first : { ok: true, status: 'applied' };
  };
  const key = `consent/${providerKey}/1/rules-hash`;
  const value = consentValue();
  const requestId = requestIdFor('mayhem', key, value);
  const request = {
    control: 'mayhem_feature_request', version: 1,
    request_id: requestId, feature: 'mayhem', key, value,
  };
  try {
    const pending = feature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, relayPayload(providerKey, request));
    await new Promise((resolve) => setTimeout(resolve, 0));
    await feature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, relayPayload(otherKey, request));
    finishFirst({ ok: false, accepted: false, status: 'error', message: 'retryable failure' });
    await pending;
    const cached = feature.processed.get(requestId);
    const otherDelivery = cached.otherTransports.get(otherKey);
    await feature._handleResultAck(relayPayload(providerKey, {
      control: 'mayhem_feature_result_ack', version: 1, to: adminKey,
      request_id: requestId, result_digest: cached.result.resultDigest,
    }));
    assert.equal(cached.acked, true);
    assert.equal(otherDelivery.acked, false);
    assert.notEqual(otherDelivery.resultTimer, null);
    await feature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, relayPayload(providerKey, request));
    assert.equal(calls, 2);
    assert.equal(feature.processed.get(requestId).result.message.response.ok, true);
    assert.equal(otherDelivery.resultTimer, null);
  } finally {
    await feature.stop();
  }
});

test('feature relay releases a writer append that never resolves so the signed request can retry', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    applyTimeoutMs: 20,
    resultRetryMs: 5,
    resultRetryMax: 2,
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';

  let appends = 0;
  writer.peer.base.append = async (operation) => {
    appends += 1;
    if (appends === 1) return await new Promise(() => {});
    writer.appended.push(operation);
    writer.state.set(`fr/${operation.value.dispatch.hash}`, {
      type: 'feature_result',
      status: 'applied',
      ok: true,
      result: { ok: true, op: operation.value.dispatch.value.op },
    });
  };

  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      queueMicrotask(() => writerFeature.handleSidechannelMessage(
        channel,
        relayPayload(providerKey, message)
      ));
      return true;
    },
  };
  writer.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      queueMicrotask(() => participantFeature.handleSidechannelMessage(
        channel,
        relayPayload(adminKey, message)
      ));
      return true;
    },
  };

  const key = `consent/${providerKey}/1/rules-hash`;
  const value = consentValue();
  const first = await participantFeature.relay(key, value);
  assert.equal(first.ok, false);
  assert.match(first.message, /apply timed out/);

  const second = await participantFeature.relay(key, value);
  assert.equal(second.ok, true);
  assert.equal(second.status, 'applied');
  assert.equal(appends, 2);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('feature result uses joined channel even when direct reconnect is unavailable', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 100,
    resultRetryMax: 2,
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';

  writer.peer.base.append = async (operation) => {
    if (isPeerAck(operation)) {
      writer.flushes.push(true);
      return;
    }
    writer.appended.push(operation);
    writer.state.set(`fr/${operation.value.dispatch.hash}`, {
      type: 'feature_result',
      status: 'applied',
      ok: true,
      result: { ok: true, op: operation.value.dispatch.value.op },
    });
  };

  let resultBroadcasts = 0;
  let acknowledgements = 0;
  let reconnects = 0;
  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control === 'mayhem_feature_request') {
        queueMicrotask(() => writerFeature.handleSidechannelMessage(
          channel,
          relayPayload(providerKey, message)
        ));
      } else if (message.control === 'mayhem_feature_result_ack') {
        acknowledgements += 1;
        queueMicrotask(() => writerFeature.handleSidechannelMessage(
          channel,
          relayPayload(providerKey, message)
        ));
      }
      return true;
    },
  };
  writer.peer.sidechannel = {
    started: true,
    async connectDirectPeer() {
      reconnects += 1;
      return false;
    },
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control !== 'mayhem_feature_result') return true;
      resultBroadcasts += 1;
      queueMicrotask(() => participantFeature.handleSidechannelMessage(
        channel,
        relayPayload(adminKey, message)
      ));
      return true;
    },
  };

  const key = `consent/${providerKey}/1/rules-hash`;
  const result = await participantFeature.relay(key, consentValue());
  await new Promise((resolve) => setTimeout(resolve, 0));

  assert.equal(result.ok, true);
  assert.equal(writer.appended.length, 1);
  assert.equal(resultBroadcasts, 1);
  assert.equal(acknowledgements, 1);
  assert.ok(reconnects >= 1);
  assert.equal(writerFeature.processed.values().next().value.acked, true);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('feature result waits briefly for direct reconnect before its first delivery', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 100,
    resultRetryMax: 1,
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';

  writer.peer.base.append = async (operation) => {
    if (isPeerAck(operation)) return;
    writer.appended.push(operation);
    writer.state.set(`fr/${operation.value.dispatch.hash}`, {
      type: 'feature_result',
      status: 'applied',
      ok: true,
      result: { ok: true, op: operation.value.dispatch.value.op },
    });
  };

  let connected = false;
  let prematureBroadcasts = 0;
  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control === 'mayhem_feature_request') {
        queueMicrotask(() => writerFeature.handleSidechannelMessage(
          channel,
          relayPayload(providerKey, message)
        ));
      } else if (message.control === 'mayhem_feature_result_ack') {
        queueMicrotask(() => writerFeature.handleSidechannelMessage(
          channel,
          relayPayload(providerKey, message)
        ));
      }
      return true;
    },
  };
  writer.peer.sidechannel = {
    started: true,
    async connectDirectPeer() {
      await new Promise((resolve) => setTimeout(resolve, 10));
      connected = true;
      return true;
    },
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control !== 'mayhem_feature_result') return true;
      if (!connected) {
        prematureBroadcasts += 1;
        return true;
      }
      queueMicrotask(() => participantFeature.handleSidechannelMessage(
        channel,
        relayPayload(adminKey, message)
      ));
      return true;
    },
  };

  const key = `consent/${providerKey}/1/rules-hash`;
  const result = await participantFeature.relay(key, consentValue());

  assert.equal(result.ok, true);
  assert.equal(writer.appended.length, 1);
  assert.equal(prematureBroadcasts, 0);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('feature relay never freezes a nonterminal pending result', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  writer.peer.base.append = async (operation) => {
    if (isPeerAck(operation)) {
      writer.flushes.push(true);
      return;
    }
    writer.appended.push(operation);
    const hash = operation.value.dispatch.hash;
    setTimeout(() => {
      writer.state.set(`fr/${hash}`, {
        type: 'feature_result',
        status: 'applied',
        ok: true,
        result: { ok: true, op: operation.value.dispatch.value.op },
      });
    }, 15);
  };
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultTimeoutMs: 5,
    resultWaitMaxMs: 30,
    resultPollMs: 1,
    resultRetryMs: 5,
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  const deliveredStatuses = [];

  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      queueMicrotask(() => writerFeature.handleSidechannelMessage(
        channel,
        relayPayload(providerKey, message)
      ));
      return true;
    },
  };
  writer.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control === 'mayhem_feature_result') {
        deliveredStatuses.push(message.response?.status);
      }
      queueMicrotask(() => participantFeature.handleSidechannelMessage(
        channel,
        relayPayload(adminKey, message)
      ));
      return true;
    },
  };

  const result = await participantFeature.relay(
    `consent/${providerKey}/1/rules-hash`,
    consentValue()
  );

  assert.equal(result.ok, true);
  assert.equal(writer.appended.length, 1);
  assert.deepEqual(deliveredStatuses, ['applied']);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('relay accepts only the dedicated channel and drops oversized feature envelopes', async () => {
  const writer = peerFor(adminKey, { writable: true });
  const writerFeature = new MayhemFeature(writer.peer, { maxMessageBytes: 512 });
  writerFeature.key = 'mayhem';
  writer.peer.sidechannel = {
    started: true,
    verifyPayload: () => true,
    broadcast: () => true,
  };
  const key = `consent/${providerKey}/1/rules-hash`;
  const value = consentValue();
  const message = {
    control: 'mayhem_feature_request',
    version: 1,
    request_id: requestIdFor('mayhem', key, value),
    feature: 'mayhem',
    key,
    value,
  };
  const payload = { from: providerKey, sig: `signed:${providerKey}`, message };

  assert.equal(await writerFeature.handleSidechannelMessage('0000intercom', payload), false);
  assert.equal(writer.appended.length, 0);
  assert.equal(await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload), true);
  assert.equal(writer.appended.length, 1);

  const oversizedValue = { ...value, padding: 'x'.repeat(1_000) };
  const oversizedPayload = {
    from: providerKey,
    sig: `signed:${providerKey}`,
    message: {
      ...message,
      request_id: requestIdFor('mayhem', key, oversizedValue),
      value: oversizedValue,
    },
  };
  assert.equal(
    await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, oversizedPayload),
    true
  );
  assert.equal(writer.appended.length, 1);
});

test('16KB relay cap fits a maximal canonical targeted spend-reserve envelope', () => {
  const participant = peerFor(providerKey);
  const feature = new MayhemFeature(participant.peer, {});
  feature.key = 'mayhem';
  const lockedRateMap = Array.from({ length: 16 }, (_, index) => ({
    unit: `unit_${String(index).padStart(2, '0')}_${'x'.repeat(53)}`,
    per_unit_au: '99999999999999999999999999999999999999',
    granularity: Number.MAX_SAFE_INTEGER,
  }));
  const voucher = {
    session_id: '11'.repeat(32),
    billing_id: '66'.repeat(32),
    billing_attempt: 0,
    billing_prior_usage: {},
    billing_prior_au_owed_cum: '0',
    rail: 'tap',
    enclave_id: '22'.repeat(32),
    price_ver: Number.MAX_SAFE_INTEGER,
    locked_rate_map: lockedRateMap,
    locked_per_req_au: '99999999999999999999999999999999999999',
    locked_min_session_au: '99999999999999999999999999999999999999',
    served_ctx: Number.MAX_SAFE_INTEGER,
    required_modalities: ['text'],
    ctx_bracket: 'z'.repeat(64),
    ctx_bracket_table_ver: Number.MAX_SAFE_INTEGER,
    max_spend_au: '99999999999999999999999999999999999999',
    checkpoint_every: { tokens: Number.MAX_SAFE_INTEGER, ms: Number.MAX_SAFE_INTEGER },
    user_sig: '33'.repeat(64),
  };
  const value = {
    op: 'spend_reserve_targeted',
    payout_revision: '77'.repeat(32),
    contract_version: CONTRACT_VERSION,
    session_id: voucher.session_id,
    epoch: Number.MAX_SAFE_INTEGER,
    at: Number.MAX_SAFE_INTEGER,
    rail: 'tap',
    user: '44'.repeat(32),
    provider: providerKey,
    enclave_id: voucher.enclave_id,
    price_ver: voucher.price_ver,
    rules_ver: Number.MAX_SAFE_INTEGER,
    served_ctx: voucher.served_ctx,
    required_modalities: voucher.required_modalities,
    ctx_bracket: voucher.ctx_bracket,
    ctx_bracket_table_ver: voucher.ctx_bracket_table_ver,
    max_spend_au: voucher.max_spend_au,
    voucher,
    provider_sig: '55'.repeat(64),
  };
  const key = `hold/targeted/tap/${value.user}/${value.epoch}/${voucher.session_id}/${'88'.repeat(32)}`;
  const message = {
    control: 'mayhem_feature_request',
    version: 1,
    request_id: requestIdFor('mayhem', key, value),
    feature: 'mayhem',
    key,
    value,
  };

  const measuredBytes = feature.relayMessageBytes(message);
  assert.ok(measuredBytes < MAYHEM_RELAY_MAX_MESSAGE_BYTES);
  assert.ok(measuredBytes > 4_000);
});

test('transport peer may relay an intent signed by an explicitly selected participant key', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, { timeoutMs: 1_000, retryMs: 100 });
  const writerFeature = new MayhemFeature(writer.peer, { timeoutMs: 1_000, retryMs: 100 });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const key = `consent/${otherKey}/1/rules-hash`;
  const value = consentValue(otherKey);
  const result = await submitMayhemFeature(participant.peer, { feature: 'mayhem', key, value });

  assert.equal(result.ok, true);
  assert.equal(writer.appended.length, 1);
  assert.equal(writer.appended[0].value.dispatch.value.sender, otherKey);
  assert.equal(writer.appended[0].value.dispatch.address, adminKey);
});

test('read-only provider relays a signed rails preference through the existing lifecycle envelope', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, { timeoutMs: 1_000, retryMs: 100 });
  const writerFeature = new MayhemFeature(writer.peer, { timeoutMs: 1_000, retryMs: 100 });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const intent = {
    op: 'set_provider_rails',
    provider: providerKey,
    rails: ['tap'],
    nonce: '11'.repeat(32),
  };
  const key = `intent/provider/${providerKey}/set_provider_rails/${'22'.repeat(32)}`;
  const value = { op: 'provider_lifecycle', intent, sig: '33'.repeat(64) };
  const result = await submitMayhemFeature(participant.peer, { feature: 'mayhem', key, value });

  assert.equal(result.ok, true);
  assert.equal(result.relayed, true);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 1);
  assert.equal(writer.appended[0].value.dispatch.address, adminKey);
  assert.deepEqual(writer.appended[0].value.dispatch.value, value);
});

const payoutRelay = async (rail, currency = null) => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, { timeoutMs: 1_000, retryMs: 100 });
  const writerFeature = new MayhemFeature(writer.peer, { timeoutMs: 1_000, retryMs: 100 });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const fiat = rail === 'fiat';
  const target = fiat ? 'acct_verified' : PeerWallet.encodeBech32mSafe('trac', b4a.from(providerKey, 'hex'));
  const intent = {
    op: 'bind_provider_payout',
    network: 'mainnet',
    admin: adminKey,
    bootstrap: '11'.repeat(32),
    context_revision: '22'.repeat(32),
    provider: providerKey,
    rail,
    currency,
    chain_id: null,
    target,
    target_wallet: fiat ? null : providerKey,
    target_signature: null,
    previous_revision: null,
    payment_config_version: 7,
    nonce: '55'.repeat(32),
    expires_after_epoch: 10,
  };
  if (!fiat) {
    intent.target_signature = fakeSignature(
      providerKey,
      b4a.from(providerPayoutTargetBindingMessage(intent))
    );
  }
  const value = {
    op: 'bind_provider_payout',
    intent,
    provider_signature: fakeSignature(
      providerKey,
      b4a.from(providerPayoutBindingMessage(intent))
    ),
  };
  const revision = b4a.toString(
    await blake3(b4a.from(providerPayoutBindingMessage(intent))),
    'hex'
  );
  const key = `payout/binding/${rail}/${providerKey}/${revision}`;
  writer.state.set('payments/current', {
    rails: ['fiat', 'tap', 'tnk'],
    fiat: { payout_currencies: ['eur', 'gbp', 'usd'] },
    tap: { chain_id: 1 },
    tnk: { network: 'mainnet' },
    ver: 7,
    set_by: adminKey,
    set_by_role: 'admin',
  });
  writer.state.set('payout/context/current', {
    payment_config_version: 7,
    revision: intent.context_revision,
  });
  writer.state.set(`payout/context/7/${intent.context_revision}`, {
    revision: intent.context_revision,
    network: 'mainnet',
    admin: adminKey,
    bootstrap: '11'.repeat(32),
    payment_config_version: 7,
    published_by: adminKey,
    published_by_role: 'admin',
  });
  writer.state.set(`prov/${providerKey}`, {
    provider: providerKey,
    status: 'active',
    accepted_rails: [rail],
  });
  return { participant, writer, participantFeature, key, value, revision, intent };
};

test('fiat relay checks signed payout currency against current policy and Stripe verification', async () => {
  for (const [currency, changes = {}, expected = false] of [
    ['gbp', {}, true],
    ['usd', {}, true],
    ['eur', {}, true],
    ['cad', { currencies: ['cad', 'eur', 'gbp', 'usd'] }, true],
    ['cad'],
    ['gbp', { currencies: 'gbp' }],
    ['gbp', { currencies: null }],
    ['GBP', { currencies: ['GBP'] }],
    ['gbp', { verification: { currency: 'eur' } }],
    ['gbp', { verification: { transfers_enabled: false } }],
    ['gbp', { verification: { payment_config_version: 6 } }],
    ['gbp', { verification: { provider: outsiderKey } }],
    ['gbp', { rails: ['tnk'] }],
  ]) {
    const { writer, participantFeature, key, value, intent } = await payoutRelay('fiat', currency);
    const payments = writer.state.get('payments/current');
    if ('currencies' in changes) payments.fiat.payout_currencies = changes.currencies;
    if (changes.rails) payments.rails = changes.rails;
    const pointer = {
      provider: providerKey,
      target: intent.target,
      revision: '33'.repeat(32),
      processor_revision: '44'.repeat(32),
    };
    const recordKey = `payout/stripe-verified/${providerKey}/${pointer.revision}`;
    writer.state.set(`payout/stripe-verified/target/${providerKey}/${intent.target}`, {
      ...pointer, record_key: recordKey,
    });
    writer.state.set(recordKey, {
      ...pointer,
      type: 'stripe_payout_verification',
      currency,
      context_revision: intent.context_revision,
      payment_config_version: intent.payment_config_version,
      details_submitted: true,
      transfers_enabled: true,
      payouts_enabled: true,
      verified_by: adminKey,
      verified_by_role: 'admin',
      ...changes.verification,
    });
    const result = await participantFeature.relay(key, value);
    assert.equal(result.ok, expected, JSON.stringify({ currency, changes }));
    assert.equal(writer.appended.length, expected ? 1 : 0);
    if (!expected) assert.match(result.message, /failed relay verification/);
  }
});

test('read-only provider relays a verified payout binding only to the sole admin writer', async () => {
  const { participant, writer, key, value, revision, intent } = await payoutRelay('tnk');
  const result = await submitMayhemFeature(participant.peer, { feature: 'mayhem', key, value });

  assert.equal(result.ok, true);
  assert.equal(result.relayed, true);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 1);
  assert.equal(writer.appended[0].value.dispatch.address, adminKey);
  assert.deepEqual(writer.appended[0].value.dispatch.value, value);

  writer.state.set(`payout/nonce/${providerKey}/${intent.nonce}`, {
    provider: providerKey,
    rail: 'tnk',
    nonce: intent.nonce,
    revision,
  });
  writer.state.set(key, {
    type: 'provider_payout_binding',
    provider: providerKey,
    rail: 'tnk',
    revision,
    nonce: intent.nonce,
    provider_signature: value.provider_signature,
    target_signature: intent.target_signature,
  });
  const restartedParticipantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  const restartedWriterFeature = new MayhemFeature(writer.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  restartedParticipantFeature.key = 'mayhem';
  restartedWriterFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = restartedParticipantFeature;
  writer.peer.protocol.instance.features.mayhem = restartedWriterFeature;
  connect(participant.peer, restartedParticipantFeature, writer.peer, restartedWriterFeature);
  connect(writer.peer, restartedWriterFeature, participant.peer, restartedParticipantFeature);

  const redelivered = await submitMayhemFeature(
    participant.peer,
    { feature: 'mayhem', key, value }
  );
  assert.equal(redelivered.ok, true);
  assert.equal(redelivered.relayed, true);
  assert.equal(writer.appended.length, 1);

  const rejected = await restartedParticipantFeature.relay(key, {
    ...value,
    intent: {
      ...intent,
      rail: 'fiat',
      currency: 'usd',
      target: 'acct_unverified',
      target_wallet: null,
      target_signature: null,
    },
  });
  assert.equal(rejected.ok, false);
  assert.match(rejected.message, /failed relay verification/);
  assert.equal(writer.appended.length, 1);
});

test('provider signs payout state from the current writer without hydrating a stale sparse view', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const contextRevision = '22'.repeat(32);
  const previousRevision = '33'.repeat(32);
  writer.state.set('payments/current', {
    rails: ['fiat', 'tap', 'tnk'],
    tap: { chain_id: 1 },
    tnk: { network: 'mainnet' },
    ver: 7,
    set_by: adminKey,
    set_by_role: 'admin',
  });
  writer.state.set('payout/context/current', {
    payment_config_version: 7,
    revision: contextRevision,
  });
  writer.state.set(`payout/context/7/${contextRevision}`, {
    revision: contextRevision,
    network: 'mainnet',
    admin: adminKey,
    bootstrap: '11'.repeat(32),
    payment_config_version: 7,
    published_by: adminKey,
    published_by_role: 'admin',
  });
  writer.state.set('epoch/apply/state', {
    updated_epoch: 41,
    pending_epoch: null,
  });
  writer.state.set('payout/params/payout_intent_max_expiry_epochs', {
    current: { value: 8, effective_epoch: 1 },
    pending: null,
  });
  writer.state.set(`prov/${providerKey}`, {
    provider: providerKey,
    status: 'active',
    accepted_rails: ['tap'],
  });
  writer.state.set(`payout/current/tap/${providerKey}`, {
    latest_revision: previousRevision,
  });
  writer.state.set(`payout/binding/tap/${providerKey}/${previousRevision}`, {
    type: 'provider_payout_binding',
    provider: providerKey,
    rail: 'tap',
    revision: previousRevision,
    target: `0x${'55'.repeat(20)}`,
  });

  const value = {
    provider: providerKey,
    rail: 'tap',
    request_nonce: '44'.repeat(32),
  };
  const result = await requestProviderPayoutContext(
    participant.peer,
    signedServiceValue(
      participant.peer,
      'provider_payout_context',
      value,
      providerKey
    )
  );

  assert.equal(result.ok, true);
  assert.equal(result.relayed, true);
  assert.equal(result.updated_epoch, 41);
  assert.equal(result.max_expiry_epochs, 8);
  assert.equal(result.previous_revision, previousRevision);
  assert.equal(result.context_revision, contextRevision);
  assert.equal(result.binding.revision, previousRevision);
  assert.equal(participant.state.has('payout/context/current'), false);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 0);
});

test('fiat payout relay keeps the active account admissible during verified rotation', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const activeTarget = 'acct_active';
  const futureTarget = 'acct_future';
  const contextRevision = '22'.repeat(32);
  const intent = {
    op: 'bind_provider_payout',
    network: 'mainnet',
    admin: adminKey,
    bootstrap: '11'.repeat(32),
    context_revision: contextRevision,
    provider: providerKey,
    rail: 'fiat',
    currency: 'usd',
    chain_id: null,
    target: activeTarget,
    target_wallet: null,
    target_signature: null,
    previous_revision: null,
    payment_config_version: 7,
    nonce: '77'.repeat(32),
    expires_after_epoch: 10,
  };
  const value = {
    op: 'bind_provider_payout',
    intent,
    provider_signature: fakeSignature(
      providerKey,
      b4a.from(providerPayoutBindingMessage(intent))
    ),
  };
  const revision = b4a.toString(
    await blake3(b4a.from(providerPayoutBindingMessage(intent))),
    'hex'
  );
  const key = `payout/binding/fiat/${providerKey}/${revision}`;
  writer.state.set('payments/current', {
    rails: ['fiat', 'tap', 'tnk'],
    fiat: {
      processor: 'stripe',
      integration_currency: 'usd',
      adaptive_pricing: true,
      payout_currencies: ['eur', 'gbp', 'usd'],
      locale: 'en',
    },
    tap: { chain_id: 1 },
    tnk: { network: 'mainnet' },
    ver: 7,
    set_by: adminKey,
    set_by_role: 'admin',
  });
  writer.state.set('payout/context/current', {
    payment_config_version: 7,
    revision: contextRevision,
  });
  writer.state.set(`payout/context/7/${contextRevision}`, {
    revision: contextRevision,
    network: 'mainnet',
    admin: adminKey,
    bootstrap: '11'.repeat(32),
    payment_config_version: 7,
    published_by: adminKey,
    published_by_role: 'admin',
  });
  writer.state.set(`prov/${providerKey}`, {
    provider: providerKey,
    status: 'active',
    accepted_rails: ['fiat'],
  });
  const activeRevision = '88'.repeat(32);
  const activeRecordKey =
    `payout/stripe-verified/${providerKey}/${activeRevision}`;
  const activeRecord = {
    type: 'stripe_payout_verification',
    revision: activeRevision,
    provider: providerKey,
    target: activeTarget,
    currency: 'usd',
    processor_revision: '99'.repeat(32),
    context_revision: contextRevision,
    payment_config_version: 7,
    details_submitted: true,
    payouts_enabled: true,
    transfers_enabled: true,
    verified_by: adminKey,
    verified_by_role: 'admin',
  };
  writer.state.set(activeRecordKey, activeRecord);
  writer.state.set(
    `payout/stripe-verified/target/${providerKey}/${activeTarget}`,
    {
      provider: providerKey,
      target: activeTarget,
      revision: activeRevision,
      processor_revision: activeRecord.processor_revision,
      record_key: activeRecordKey,
    }
  );
  writer.state.set(`payout/stripe-verified/current/${providerKey}`, {
    provider: providerKey,
    target: futureTarget,
    revision: 'aa'.repeat(32),
    processor_revision: 'ab'.repeat(32),
    record_key: `payout/stripe-verified/${providerKey}/${'aa'.repeat(32)}`,
  });

  const accepted = await submitMayhemFeature(
    participant.peer,
    { feature: 'mayhem', key, value }
  );
  assert.equal(accepted.ok, true);
  assert.equal(accepted.relayed, true);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 1);
});

test('read-only provider relay verifies an exact TAP wallet co-signature', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const targetPrivateKey = b4a.alloc(32, 7);
  const targetPublicKey = secp256k1.getPublicKey(targetPrivateKey, false);
  const target = `0x${b4a.toString(
    keccak256(targetPublicKey.subarray(1)).subarray(12),
    'hex'
  )}`;
  const intent = {
    op: 'bind_provider_payout',
    network: 'mainnet',
    admin: adminKey,
    bootstrap: '11'.repeat(32),
    context_revision: '22'.repeat(32),
    provider: providerKey,
    rail: 'tap',
    currency: null,
    chain_id: 1,
    target,
    target_wallet: null,
    target_signature: null,
    previous_revision: null,
    payment_config_version: 7,
    nonce: '66'.repeat(32),
    expires_after_epoch: 10,
  };
  intent.target_signature = signEthereumPersonalMessage(
    targetPrivateKey,
    providerPayoutTargetBindingMessage(intent)
  );
  const value = {
    op: 'bind_provider_payout',
    intent,
    provider_signature: fakeSignature(
      providerKey,
      b4a.from(providerPayoutBindingMessage(intent))
    ),
  };
  const revision = b4a.toString(
    await blake3(b4a.from(providerPayoutBindingMessage(intent))),
    'hex'
  );
  const key = `payout/binding/tap/${providerKey}/${revision}`;
  writer.state.set('payments/current', {
    rails: ['fiat', 'tap', 'tnk'],
    tap: { chain_id: 1 },
    tnk: { network: 'mainnet' },
    ver: 7,
    set_by: adminKey,
    set_by_role: 'admin',
  });
  writer.state.set('payout/context/current', {
    payment_config_version: 7,
    revision: intent.context_revision,
  });
  writer.state.set(`payout/context/7/${intent.context_revision}`, {
    revision: intent.context_revision,
    network: 'mainnet',
    admin: adminKey,
    bootstrap: '11'.repeat(32),
    payment_config_version: 7,
    published_by: adminKey,
    published_by_role: 'admin',
  });
  writer.state.set(`prov/${providerKey}`, {
    provider: providerKey,
    status: 'active',
    accepted_rails: ['tap'],
  });

  const accepted = await submitMayhemFeature(
    participant.peer,
    { feature: 'mayhem', key, value }
  );
  assert.equal(accepted.ok, true);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 1);

  const substituted = structuredClone(value);
  substituted.intent.chain_id = 61_000;
  substituted.provider_signature = fakeSignature(
    providerKey,
    b4a.from(providerPayoutBindingMessage(substituted.intent))
  );
  const substitutedRevision = b4a.toString(
    await blake3(b4a.from(providerPayoutBindingMessage(substituted.intent))),
    'hex'
  );
  const rejected = await participantFeature.relay(
    `payout/binding/tap/${providerKey}/${substitutedRevision}`,
    substituted
  );
  assert.equal(rejected.ok, false);
  assert.match(rejected.message, /failed relay verification/);
  assert.equal(writer.appended.length, 1);
});

test('non-admin read-only transport relays a valid admin-signed tx without gaining writer authority', async () => {
  const workstation = peerFor(otherKey);
  const writer = peerFor(adminKey, { writable: true });
  const workstationFeature = new MayhemFeature(workstation.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  workstationFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  workstation.peer.protocol.instance.features.mayhem = workstationFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(workstation.peer, workstationFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, workstation.peer, workstationFeature);

  const preparedCommand = {
    type: 'setParams',
    value: {
      zeta: 'preserve-first',
      op: 'set_params',
      submitted_at: 90_000,
      effective_at: 93_600,
      values: { fee_bps: 1_500 },
      alpha: 'preserve-last',
    },
  };
  const value = await signedAdminTxValue(preparedCommand);
  const tx = value.tx;
  const key = `admin/contract-tx/${tx}`;
  const server = createServer(workstation.peer);
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const address = server.address();
  let first;
  try {
    const response = await fetch(`http://127.0.0.1:${address.port}/v1/contract/feature`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ feature: 'mayhem', key, value }),
    });
    assert.equal(response.status, 200);
    first = await response.json();
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
  const replay = await submitMayhemFeature(workstation.peer, {
    feature: 'mayhem',
    key,
    value,
  });

  assert.equal(first.ok, true);
  assert.equal(first.status, 'applied');
  assert.equal(first.relayed, true);
  assert.deepEqual(replay.result, first.result);
  assert.equal(
    JSON.stringify(writer.appended[0].value.dispatch.value.prepared_command),
    JSON.stringify(value.prepared_command),
    'prepared admin command key order must survive the relay unchanged'
  );
  assert.equal(workstation.appended.length, 0);
  assert.equal(writer.appended.length, 1);
  assert.equal(workstation.peer.base.writable, false);

  const forgedValue = await signedAdminTxValue(
    preparedCommand,
    { nonce: 'de'.repeat(32) }
  );
  const forged = await submitMayhemFeature(workstation.peer, {
    feature: 'mayhem',
    key: `admin/contract-tx/${forgedValue.tx}`,
    value: {
      ...forgedValue,
      signature: fakeSignature(otherKey, b4a.from(forgedValue.tx, 'hex')),
    },
  });
  assert.equal(forged.ok, false);
  assert.match(forged.message, /invalid admin contract transaction signature/i);
  assert.equal(writer.appended.length, 1);
  assert.equal(workstation.peer.base.writable, false);

  const wrongNetwork = await signedAdminTxValue(preparedCommand, {
    nonce: 'df'.repeat(32),
    context: {
      ...adminTxContext,
      subnet_bootstrap: '99'.repeat(32),
    },
  });
  const crossStoreReplay = await submitMayhemFeature(workstation.peer, {
    feature: 'mayhem',
    key: `admin/contract-tx/${wrongNetwork.tx}`,
    value: wrongNetwork,
  });
  assert.equal(crossStoreReplay.ok, false);
  assert.match(crossStoreReplay.message, /context does not match/i);
  assert.equal(writer.appended.length, 1);
  assert.equal(workstation.peer.base.writable, false);
});

test('read-only user relays a dual-signed TAP account binding to the admin appender', async () => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, { timeoutMs: 1_000, retryMs: 100 });
  const writerFeature = new MayhemFeature(writer.peer, { timeoutMs: 1_000, retryMs: 100 });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const key = `tap_account/${providerKey}/${'44'.repeat(32)}`;
  const value = {
    op: 'tap_account_bind',
    user: providerKey,
    ethereum_address: `0x${'55'.repeat(20)}`,
    chain_id: 1,
    pool_address: `0x${'66'.repeat(20)}`,
    user_sig: '77'.repeat(64),
    ethereum_sig: `0x${'88'.repeat(65)}`,
  };
  const result = await submitMayhemFeature(participant.peer, { feature: 'mayhem', key, value });

  assert.equal(result.ok, true);
  assert.equal(result.relayed, true);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 1);
  assert.equal(writer.appended[0].value.dispatch.address, adminKey);
  assert.deepEqual(writer.appended[0].value.dispatch.value, value);
});

test('read-only transport relays a wallet-signed Stripe checkout without appending', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  let serviceCalls = 0;
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
    async serviceHandler(service, value) {
      serviceCalls += 1;
      assert.equal(service, 'stripe_checkout');
      assert.deepEqual(value, stripeCheckoutValue());
      return {
        ok: true,
        rail: 'fiat',
        processor_rail: 'stripe',
        checkout_session: {
          id: 'cs_live_test',
          url: 'https://checkout.stripe.com/c/pay/cs_live_test',
        },
      };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const checkout = stripeCheckoutValue();
  const result = await requestStripeCheckout(
    participant.peer,
    signedServiceValue(signer.peer, 'stripe_checkout', checkout, otherKey)
  );

  assert.equal(result.ok, true);
  assert.equal(result.relayed, true);
  assert.equal(result.checkout_session.url, 'https://checkout.stripe.com/c/pay/cs_live_test');
  assert.equal(serviceCalls, 1);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 0);
  assert.equal(writer.flushes.length, 0);
});

test('service relay evicts rejected results so state-dependent retries re-evaluate', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  let serviceCalls = 0;
  let rejectNext = true;
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
    async serviceHandler(service, value) {
      serviceCalls += 1;
      assert.equal(service, 'stripe_checkout');
      assert.deepEqual(value, stripeCheckoutValue());
      if (rejectNext) {
        rejectNext = false;
        return {
          ok: false,
          status: 'rejected',
          message: 'Rules consent required before checkout.',
        };
      }
      return {
        ok: true,
        rail: 'fiat',
        processor_rail: 'stripe',
        checkout_session: {
          id: 'cs_live_retry',
          url: 'https://checkout.stripe.com/c/pay/cs_live_retry',
        },
      };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const checkout = stripeCheckoutValue();
  const signed = signedServiceValue(signer.peer, 'stripe_checkout', checkout, otherKey);
  const requestId = serviceRequestIdFor('stripe_checkout', signed);
  const rejected = await requestStripeCheckout(participant.peer, signed);
  await new Promise((resolve) => setTimeout(resolve, 0));
  const accepted = await requestStripeCheckout(participant.peer, signed);

  assert.equal(rejected.ok, false);
  assert.match(rejected.message, /Rules consent required/);
  assert.equal(accepted.ok, true);
  assert.equal(accepted.checkout_session.url, 'https://checkout.stripe.com/c/pay/cs_live_retry');
  assert.equal(serviceCalls, 2);
  assert.equal(writerFeature.serviceProcessed.has(requestId), true);
  assert.equal(participantFeature.serviceCompleted.has(requestId), true);
});

test('Stripe checkout relay rejects caller-selected currency before forwarding', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const participantFeature = new MayhemFeature(participant.peer, {});
  participantFeature.key = 'mayhem';
  let broadcasts = 0;
  participant.peer.sidechannel = {
    started: true,
    broadcast() {
      broadcasts += 1;
      return true;
    },
  };
  const checkout = { ...stripeCheckoutValue(), currency: 'gbp' };
  await assert.rejects(
    participantFeature.requestService(
      'stripe_checkout',
      signedServiceValue(signer.peer, 'stripe_checkout', checkout, otherKey)
    ),
    /Invalid Mayhem service request signature/
  );
  assert.equal(broadcasts, 0);
});

test('Stripe checkout relay rejects noncanonical presentation and locale before forwarding', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const participantFeature = new MayhemFeature(participant.peer, {});
  participantFeature.key = 'mayhem';
  let broadcasts = 0;
  participant.peer.sidechannel = {
    started: true,
    broadcast() {
      broadcasts += 1;
      return true;
    },
  };
  for (const checkout of [
    { ...stripeCheckoutValue(), presentation: 'manual' },
    { ...stripeCheckoutValue(), locale: 'de' },
  ]) {
    await assert.rejects(
      participantFeature.requestService(
        'stripe_checkout',
        signedServiceValue(signer.peer, 'stripe_checkout', checkout, otherKey)
      ),
      /Invalid Mayhem service request signature/
    );
  }
  assert.equal(broadcasts, 0);
});

test('Stripe service result retries the exact cache after drop and reconnect until ACK', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  let serviceCalls = 0;
  let acknowledgements = 0;
  let reconnects = 0;
  const sentResults = [];
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 5,
    resultRetryMax: 4,
    async serviceHandler() {
      serviceCalls += 1;
      return {
        ok: true,
        checkout_session: { url: 'https://checkout.stripe.com/c/pay/reliable' },
      };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;

  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control === 'mayhem_service_result_ack') acknowledgements += 1;
      queueMicrotask(() => writerFeature.handleSidechannelMessage(
        channel,
        relayPayload(otherKey, message)
      ));
      return true;
    },
  };
  let reconnectTimer = null;
  const writerSidechannel = {
    started: true,
    async connectDirectPeer() {
      reconnects += 1;
      return true;
    },
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      sentResults.push(JSON.stringify(message));
      if (sentResults.length === 1) {
        writer.peer.sidechannel = { started: false };
        reconnectTimer = setTimeout(() => {
          writer.peer.sidechannel = writerSidechannel;
        }, 8);
        return true;
      }
      queueMicrotask(() => participantFeature.handleSidechannelMessage(
        channel,
        relayPayload(adminKey, message)
      ));
      return true;
    },
  };
  writer.peer.sidechannel = writerSidechannel;

  const result = await requestStripeCheckout(
    participant.peer,
    signedServiceValue(signer.peer, 'stripe_checkout', stripeCheckoutValue(), otherKey)
  );
  await new Promise((resolve) => setTimeout(resolve, 40));

  assert.equal(result.ok, true);
  assert.equal(result.checkout_session.url, 'https://checkout.stripe.com/c/pay/reliable');
  assert.equal(serviceCalls, 1);
  assert.equal(sentResults.length, 2);
  assert.equal(sentResults[0], sentResults[1]);
  assert.equal(acknowledgements, 1);
  assert.equal(reconnects, 2);
  if (reconnectTimer !== null) clearTimeout(reconnectTimer);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('Stripe service result uses joined channel before a slow direct reconnect times out', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  let serviceCalls = 0;
  let resultBroadcasts = 0;
  let acknowledgements = 0;
  let reconnects = 0;
  let reconnectFinished = false;
  let broadcastBeforeReconnect = false;
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 100,
    resultRetryMax: 2,
    resultConnectGraceMs: 5,
    async serviceHandler() {
      serviceCalls += 1;
      return {
        ok: true,
        rail: 'fiat',
        processor_rail: 'stripe',
        checkout_session: {
          id: 'cs_live_joined_channel',
          url: 'https://checkout.stripe.com/c/pay/joined-channel',
        },
      };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;

  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control === 'mayhem_service_result_ack') acknowledgements += 1;
      queueMicrotask(() => writerFeature.handleSidechannelMessage(
        channel,
        relayPayload(otherKey, message)
      ));
      return true;
    },
  };
  writer.peer.sidechannel = {
    started: true,
    async connectDirectPeer() {
      reconnects += 1;
      await new Promise((resolve) => setTimeout(resolve, 30));
      reconnectFinished = true;
      return false;
    },
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control !== 'mayhem_service_result') return true;
      resultBroadcasts += 1;
      if (!reconnectFinished) broadcastBeforeReconnect = true;
      queueMicrotask(() => participantFeature.handleSidechannelMessage(
        channel,
        relayPayload(adminKey, message)
      ));
      return true;
    },
  };

  const result = await requestStripeCheckout(
    participant.peer,
    signedServiceValue(signer.peer, 'stripe_checkout', stripeCheckoutValue(), otherKey)
  );
  await new Promise((resolve) => setTimeout(resolve, 0));

  assert.equal(result.ok, true);
  assert.equal(result.relayed, true);
  assert.equal(result.checkout_session.url, 'https://checkout.stripe.com/c/pay/joined-channel');
  assert.equal(serviceCalls, 1);
  assert.equal(resultBroadcasts, 1);
  assert.equal(broadcastBeforeReconnect, true);
  assert.equal(acknowledgements, 1);
  assert.ok(reconnects >= 1);
  assert.equal(writerFeature.serviceProcessed.values().next().value.acked, true);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('Stripe service result waits briefly for direct reconnect before its first delivery', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 100,
    resultRetryMax: 1,
    async serviceHandler() {
      return {
        ok: true,
        checkout_session: { url: 'https://checkout.stripe.com/c/pay/reconnect-first' },
      };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;

  let connected = false;
  let prematureBroadcasts = 0;
  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control === 'mayhem_service_result_ack') {
        queueMicrotask(() => writerFeature.handleSidechannelMessage(
          channel,
          relayPayload(otherKey, message)
        ));
      } else {
        queueMicrotask(() => writerFeature.handleSidechannelMessage(
          channel,
          relayPayload(otherKey, message)
        ));
      }
      return true;
    },
  };
  writer.peer.sidechannel = {
    started: true,
    async connectDirectPeer() {
      await new Promise((resolve) => setTimeout(resolve, 10));
      connected = true;
      return true;
    },
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control !== 'mayhem_service_result') return true;
      if (!connected) {
        prematureBroadcasts += 1;
        return true;
      }
      queueMicrotask(() => participantFeature.handleSidechannelMessage(
        channel,
        relayPayload(adminKey, message)
      ));
      return true;
    },
  };

  const result = await requestStripeCheckout(
    participant.peer,
    signedServiceValue(signer.peer, 'stripe_checkout', stripeCheckoutValue(), otherKey)
  );

  assert.equal(result.ok, true);
  assert.equal(result.checkout_session.url, 'https://checkout.stripe.com/c/pay/reconnect-first');
  assert.equal(prematureBroadcasts, 0);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('duplicate Stripe service result is ACKed without duplicate CLI completion', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  let serviceCalls = 0;
  let completions = 0;
  let acknowledgements = 0;
  let resultMessage = null;
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 500,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 20,
    resultRetryMax: 3,
    async serviceHandler() {
      serviceCalls += 1;
      return {
        ok: true,
        checkout_session: { url: 'https://checkout.stripe.com/c/pay/duplicate-safe' },
      };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  participant.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      if (message.control === 'mayhem_service_result_ack') acknowledgements += 1;
      queueMicrotask(() => writerFeature.handleSidechannelMessage(
        channel,
        relayPayload(otherKey, message)
      ));
      return true;
    },
  };
  writer.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      resultMessage = message;
      queueMicrotask(() => participantFeature.handleSidechannelMessage(
        channel,
        relayPayload(adminKey, message)
      ));
      return true;
    },
  };

  const requested = requestStripeCheckout(
    participant.peer,
    signedServiceValue(signer.peer, 'stripe_checkout', stripeCheckoutValue(), otherKey)
  ).then((result) => {
    completions += 1;
    return result;
  });
  const result = await requested;
  assert.equal(result.ok, true);
  assert.ok(resultMessage);
  assert.equal(acknowledgements, 1);

  await participantFeature.handleSidechannelMessage(
    MAYHEM_RELAY_CHANNEL,
    relayPayload(adminKey, resultMessage)
  );
  await new Promise((resolve) => setTimeout(resolve, 0));

  assert.equal(acknowledgements, 2);
  assert.equal(completions, 1);
  assert.equal(serviceCalls, 1);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('Stripe service result ACK rejects forged, wrong-request, and wrong-digest frames', async () => {
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  let serviceCalls = 0;
  const sentResults = [];
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 50,
    resultRetryMax: 3,
    async serviceHandler() {
      serviceCalls += 1;
      return {
        ok: true,
        checkout_session: { url: 'https://checkout.stripe.com/c/pay/ack-test' },
      };
    },
  });
  writerFeature.key = 'mayhem';
  writer.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(_channel, message) {
      sentResults.push(message);
      return true;
    },
  };
  const value = signedServiceValue(signer.peer, 'stripe_checkout', stripeCheckoutValue());
  const requestId = serviceRequestIdFor('stripe_checkout', value);
  await writerFeature.handleSidechannelMessage(
    MAYHEM_RELAY_CHANNEL,
    relayPayload(providerKey, {
      control: 'mayhem_service_request',
      version: 1,
      request_id: requestId,
      service: 'stripe_checkout',
      value,
    })
  );
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(sentResults.length, 1);
  const resultMessage = sentResults[0];
  const cached = writerFeature.serviceProcessed.get(requestId);
  const ack = {
    control: 'mayhem_service_result_ack',
    version: 1,
    request_id: requestId,
    result_digest: resultMessage.result_digest,
    to: adminKey,
  };

  await writerFeature.handleSidechannelMessage(
    MAYHEM_RELAY_CHANNEL,
    relayPayload(providerKey, ack, `signed:${otherKey}`)
  );
  assert.equal(cached.acked, false);
  await writerFeature.handleSidechannelMessage(
    MAYHEM_RELAY_CHANNEL,
    relayPayload(providerKey, { ...ack, request_id: 'f'.repeat(64) })
  );
  assert.equal(cached.acked, false);
  await writerFeature.handleSidechannelMessage(
    MAYHEM_RELAY_CHANNEL,
    relayPayload(providerKey, { ...ack, result_digest: 'e'.repeat(64) })
  );
  assert.equal(cached.acked, false);

  await writerFeature.handleSidechannelMessage(
    MAYHEM_RELAY_CHANNEL,
    relayPayload(providerKey, ack)
  );
  assert.equal(cached.acked, true);
  assert.equal(cached.resultTimer, null);
  await new Promise((resolve) => setTimeout(resolve, 60));
  assert.equal(sentResults.length, 1);
  assert.equal(serviceCalls, 1);
  await writerFeature.stop();
  assert.equal(writerFeature.serviceProcessed.size, 0);
});

test('Stripe service relay delivers a checkout URL payload around 4 KiB', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const checkoutUrl = `https://checkout.stripe.com/c/pay/${'x'.repeat(4_000)}`;
  let serviceCalls = 0;
  const participantFeature = new MayhemFeature(participant.peer, { timeoutMs: 500 });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 5,
    async serviceHandler() {
      serviceCalls += 1;
      return { ok: true, checkout_session: { url: checkoutUrl } };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const result = await requestStripeCheckout(
    participant.peer,
    signedServiceValue(signer.peer, 'stripe_checkout', stripeCheckoutValue(), otherKey)
  );

  assert.equal(result.ok, true);
  assert.equal(result.checkout_session.url, checkoutUrl);
  assert.ok(result.checkout_session.url.length > 4_000);
  assert.equal(serviceCalls, 1);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('oversized Stripe service result returns an explicit bounded error once', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  let serviceCalls = 0;
  const participantFeature = new MayhemFeature(participant.peer, { timeoutMs: 500 });
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 5,
    async serviceHandler() {
      serviceCalls += 1;
      return {
        ok: true,
        checkout_session: {
          url: `https://checkout.stripe.com/c/pay/${'x'.repeat(MAYHEM_RELAY_MAX_MESSAGE_BYTES)}`,
        },
      };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);
  const request = signedServiceValue(
    signer.peer,
    'stripe_checkout',
    stripeCheckoutValue(),
    otherKey
  );

  const result = await requestStripeCheckout(participant.peer, request);
  const replay = await requestStripeCheckout(participant.peer, request);

  assert.equal(result.ok, false);
  assert.equal(result.status, 'rejected');
  assert.match(
    result.message,
    new RegExp(`service result exceeds ${MAYHEM_RELAY_MAX_MESSAGE_BYTES} bytes`, 'i')
  );
  assert.equal(result.checkout_session, undefined);
  assert.deepEqual(replay, result);
  assert.equal(serviceCalls, 1);
  assert.ok(writerFeature.relayMessageBytes(
    writerFeature.serviceProcessed.values().next().value.result.message
  ) <= MAYHEM_RELAY_MAX_MESSAGE_BYTES);
  await participantFeature.stop();
  await writerFeature.stop();
});

test('read-only transport relays wallet-signed Stripe Connect onboarding without appending', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  let serviceCalls = 0;
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
    async serviceHandler(service, value) {
      serviceCalls += 1;
      assert.equal(service, 'stripe_connect_onboard');
      assert.deepEqual(value, stripeConnectValue());
      return {
        ok: true,
        rail: 'fiat',
        processor_rail: 'stripe',
        provider: providerKey,
        account: { id: 'acct_test_provider', ready: false },
        onboarding: { url: 'https://connect.stripe.com/setup/test' },
      };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const result = await requestStripeConnect(
    participant.peer,
    'stripe_connect_onboard',
    signedServiceValue(signer.peer, 'stripe_connect_onboard', stripeConnectValue(), otherKey)
  );

  assert.equal(result.ok, true);
  assert.equal(result.relayed, true);
  assert.equal(result.onboarding.url, 'https://connect.stripe.com/setup/test');
  assert.equal(serviceCalls, 1);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 0);
  assert.equal(writer.flushes.length, 0);
});

test('read-only provider relays bounded Stripe Standard adoption without an account id', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  // The CLI can poll readiness for 900 seconds, but its signed request must
  // still fit the existing 600-second consent limit.
  const adoption = stripeConnectAdoptValue(providerKey, {
    country: 'US',
    consent_expires_at: Math.floor(Date.now() / 1_000) + 600,
  });
  const signed = signedServiceValue(
    signer.peer,
    'stripe_connect_adopt',
    adoption,
    otherKey
  );
  let serviceCalls = 0;
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
    async serviceHandler(service, value, authorization) {
      serviceCalls += 1;
      assert.equal(service, 'stripe_connect_adopt');
      assert.deepEqual(value, adoption);
      assert.equal(authorization.actor, providerKey);
      assert.equal(authorization.signature, signed.signature);
      assert.equal(Object.hasOwn(value, 'account_id'), false);
      return {
        ok: true,
        rail: 'fiat',
        processor_rail: 'stripe',
        provider: providerKey,
        status: 'consent_required',
        account: null,
        onboarding: { url: 'https://connect.stripe.com/oauth/authorize?state=test' },
      };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const result = await requestStripeConnect(
    participant.peer,
    'stripe_connect_adopt',
    signed
  );
  const replay = await requestStripeConnect(
    participant.peer,
    'stripe_connect_adopt',
    signed
  );

  assert.equal(result.ok, true);
  assert.deepEqual(replay, result);
  assert.equal(result.relayed, true);
  assert.equal(result.status, 'consent_required');
  assert.equal(serviceCalls, 1);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 0);
});

test('Stripe service verification survives the pinned peer-wallet wrapper', async () => {
  const seed = b4a.alloc(sodium.crypto_sign_SEEDBYTES, 23);
  const publicKey = b4a.alloc(sodium.crypto_sign_PUBLICKEYBYTES);
  const secretKey = b4a.alloc(sodium.crypto_sign_SECRETKEYBYTES);
  sodium.crypto_sign_seed_keypair(publicKey, secretKey, seed);
  const actor = b4a.toString(publicKey, 'hex');
  const payload = stripeConnectAdoptValue(actor);
  const envelope = {
    actor,
    admin: adminKey,
    payload,
    signing_version: 1,
    transport: adminKey,
  };
  const signature = b4a.alloc(sodium.crypto_sign_BYTES);
  sodium.crypto_sign_detached(
    signature,
    b4a.from(serviceSigningMessage('stripe_connect_adopt', envelope)),
    secretKey
  );

  const writer = peerFor(adminKey, { writable: true });
  writer.peer.wallet.verify = () => {
    throw new TypeError('pinned peer-wallet wrapper has no static verifier');
  };
  const feature = new MayhemFeature(writer.peer, {
    async serviceHandler(service, value) {
      assert.equal(service, 'stripe_connect_adopt');
      assert.deepEqual(value, payload);
      return { ok: true };
    },
  });
  feature.key = 'mayhem';

  const result = await feature.requestService('stripe_connect_adopt', {
    ...envelope,
    signature: b4a.toString(signature, 'hex'),
  });
  assert.deepEqual(result, { ok: true });
});

test('Stripe Standard adoption rejects typed accounts, stale consent, and forged actors locally', async () => {
  const transport = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const feature = new MayhemFeature(transport.peer, {});
  feature.key = 'mayhem';
  let broadcasts = 0;
  transport.peer.sidechannel = {
    started: true,
    broadcast() {
      broadcasts += 1;
      return true;
    },
  };
  const invalid = [
    { ...stripeConnectAdoptValue(), account_id: 'acct_forbidden' },
    stripeConnectAdoptValue(providerKey, {
      consent_expires_at: Math.floor(Date.now() / 1_000) - 1,
    }),
    stripeConnectAdoptValue(providerKey, {
      consent_expires_at: Math.floor(Date.now() / 1_000) + 900,
    }),
    stripeConnectAdoptValue(providerKey, { country: 'de' }),
  ];
  for (const payload of invalid) {
    await assert.rejects(
      feature.requestService(
        'stripe_connect_adopt',
        signedServiceValue(signer.peer, 'stripe_connect_adopt', payload, otherKey)
      ),
      /Invalid Mayhem service request signature/
    );
  }
  await assert.rejects(
    feature.requestService(
      'stripe_connect_adopt',
      signedServiceValue(
        transport.peer,
        'stripe_connect_adopt',
        stripeConnectAdoptValue(),
        otherKey
      )
    ),
    /Invalid Mayhem service request signature/
  );
  assert.equal(broadcasts, 0);
});

test('read-only transport relays dual-provider-signed Stripe Connect relink consent once', async () => {
  const participant = peerFor(otherKey);
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const relinkValue = stripeConnectRelinkValue();
  const relinkRequest = signedServiceValue(
    signer.peer,
    'stripe_connect_relink',
    relinkValue,
    otherKey
  );
  let serviceCalls = 0;
  const participantFeature = new MayhemFeature(participant.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
  });
  const writerFeature = new MayhemFeature(writer.peer, {
    timeoutMs: 1_000,
    retryMs: 100,
    async serviceHandler(service, value, authorization) {
      serviceCalls += 1;
      assert.equal(service, 'stripe_connect_relink');
      assert.deepEqual(value, relinkValue);
      assert.equal(authorization.actor, providerKey);
      assert.equal(authorization.transport, otherKey);
      assert.equal(authorization.signature, relinkRequest.signature);
      return {
        ok: true,
        rail: 'fiat',
        processor_rail: 'stripe',
        provider: providerKey,
        source_provider: otherKey,
        status: 'consent_required',
        account: null,
        onboarding: { url: 'https://connect.stripe.com/oauth/authorize?state=test' },
      };
    },
  });
  participantFeature.key = 'mayhem';
  writerFeature.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = participantFeature;
  writer.peer.protocol.instance.features.mayhem = writerFeature;
  connect(participant.peer, participantFeature, writer.peer, writerFeature);
  connect(writer.peer, writerFeature, participant.peer, participantFeature);

  const result = await requestStripeConnect(
    participant.peer,
    'stripe_connect_relink',
    relinkRequest
  );
  const replay = await requestStripeConnect(
    participant.peer,
    'stripe_connect_relink',
    relinkRequest
  );

  assert.equal(result.ok, true);
  assert.deepEqual(replay, result);
  assert.equal(result.relayed, true);
  assert.equal(result.status, 'consent_required');
  assert.match(result.onboarding.url, /^https:\/\/connect\.stripe\.com\//);
  assert.equal(serviceCalls, 1);
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 0);
});

test('Stripe relink rejects stale, source-forged, target-forged, and substituted consent locally', async () => {
  const participant = peerFor(otherKey);
  const target = peerFor(providerKey);
  const feature = new MayhemFeature(participant.peer, {});
  feature.key = 'mayhem';
  let broadcasts = 0;
  participant.peer.sidechannel = {
    started: true,
    broadcast() {
      broadcasts += 1;
      return true;
    },
  };

  const valid = stripeConnectRelinkValue();
  const forged = {
    ...valid,
    source_consent_signature: fakeSignature(providerKey, stripeConnectRelinkConsentMessage(valid)),
  };
  const substituted = {
    ...valid,
    account_id: 'acct_substituted_longer',
  };
  const stale = stripeConnectRelinkValue(providerKey, {
    consent_expires_at: Math.floor(Date.now() / 1_000) - 1,
  });

  for (const payload of [forged, substituted, stale]) {
    await assert.rejects(
      feature.requestService(
        'stripe_connect_relink',
        signedServiceValue(target.peer, 'stripe_connect_relink', payload, otherKey)
      ),
      /Invalid Mayhem service request signature/
    );
  }
  await assert.rejects(
    feature.requestService(
      'stripe_connect_relink',
      signedServiceValue(participant.peer, 'stripe_connect_relink', valid, otherKey)
    ),
    /Invalid Mayhem service request signature/
  );
  assert.equal(broadcasts, 0);
});

test('Stripe Connect service relay rejects a forged provider signature locally', async () => {
  const participant = peerFor(providerKey);
  const participantFeature = new MayhemFeature(participant.peer, {});
  participantFeature.key = 'mayhem';
  let broadcasts = 0;
  participant.peer.sidechannel = {
    started: true,
    broadcast() {
      broadcasts += 1;
      return true;
    },
  };

  await assert.rejects(
    participantFeature.requestService(
      'stripe_connect_onboard',
      signedServiceValue(participant.peer, 'stripe_connect_onboard', stripeConnectValue(otherKey))
    ),
    /Invalid Mayhem service request signature/
  );
  assert.equal(broadcasts, 0);
});

test('Stripe service relay rejects a signed request replayed through another transport', async () => {
  const signer = peerFor(providerKey);
  const attacker = peerFor(otherKey);
  const attackerFeature = new MayhemFeature(attacker.peer, {});
  attackerFeature.key = 'mayhem';
  let broadcasts = 0;
  attacker.peer.sidechannel = {
    started: true,
    broadcast: () => {
      broadcasts += 1;
      return true;
    },
  };

  const value = signedServiceValue(
    signer.peer,
    'stripe_connect_onboard',
    stripeConnectValue(),
    providerKey
  );
  await assert.rejects(
    attackerFeature.requestService('stripe_connect_onboard', value),
    /Invalid Mayhem service request signature/
  );
  assert.equal(broadcasts, 0);
});

test('service relay keeps separately authorized transports distinct and acknowledges both', async () => {
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  let calls = 0;
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMs: 5,
    async serviceHandler() {
      calls += 1;
      return { ok: true, checkout_session: { url: 'https://checkout.stripe.com/c/pay/test' } };
    },
  });
  writerFeature.key = 'mayhem';
  const participants = [providerKey, otherKey].map((key) => {
    const participant = peerFor(key);
    const feature = new MayhemFeature(participant.peer, { timeoutMs: 500, retryMs: 1_000 });
    feature.key = 'mayhem';
    connect(participant.peer, feature, writer.peer, writerFeature);
    return { key, feature };
  });
  writer.peer.sidechannel = {
    started: true,
    connectDirectPeer: async () => true,
    verifyPayload: verifyRelayPayload,
    broadcast(channel, message) {
      for (const { feature } of participants) {
        queueMicrotask(() => feature.handleSidechannelMessage(channel, relayPayload(adminKey, message)));
      }
      return true;
    },
  };
  try {
    const results = await Promise.all(participants.map(({ key, feature }) => feature.requestService(
      'stripe_checkout',
      signedServiceValue(signer.peer, 'stripe_checkout', stripeCheckoutValue(), key)
    )));
    await new Promise((resolve) => setTimeout(resolve, 0));
    assert.deepEqual(results.map((result) => result.ok), [true, true]);
    assert.notEqual(results[0].request_id, results[1].request_id);
    assert.equal(calls, 2);
    assert.equal(writer.appended.length, 0);
    for (const result of results) {
      assert.equal(writerFeature.serviceProcessed.get(result.request_id).acked, true);
    }
  } finally {
    await Promise.all(participants.map(({ feature }) => feature.stop()));
    await writerFeature.stop();
  }
});

test('Stripe service relay binds the request identity and deduplicates retries', async () => {
  const participant = peerFor(providerKey);
  const participantFeature = new MayhemFeature(participant.peer, {});
  participantFeature.key = 'mayhem';
  let broadcasts = 0;
  participant.peer.sidechannel = {
    started: true,
    broadcast() {
      broadcasts += 1;
      return true;
    },
  };
  await assert.rejects(
    participantFeature.requestService(
      'stripe_checkout',
      signedServiceValue(participant.peer, 'stripe_checkout', stripeCheckoutValue(otherKey))
    ),
    /Invalid Mayhem service request signature/
  );
  assert.equal(broadcasts, 0);

  const writer = peerFor(adminKey, { writable: true });
  let serviceCalls = 0;
  const writerFeature = new MayhemFeature(writer.peer, {
    async serviceHandler() {
      serviceCalls += 1;
      return { ok: true, checkout_session: { url: 'https://checkout.stripe.com/c/pay/test' } };
    },
  });
  writerFeature.key = 'mayhem';
  writer.peer.sidechannel = {
    started: true,
    verifyPayload: () => true,
    broadcast: () => true,
  };
  const value = signedServiceValue(
    participant.peer,
    'stripe_checkout',
    stripeCheckoutValue(),
    otherKey
  );
  const requestId = serviceRequestIdFor('stripe_checkout', value);
  const payload = {
    from: otherKey,
    sig: `signed:${otherKey}`,
    message: {
      control: 'mayhem_service_request',
      version: 1,
      request_id: requestId,
      service: 'stripe_checkout',
      value,
    },
  };

  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);
  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);
  assert.equal(serviceCalls, 1);
  assert.equal(writer.appended.length, 0);
});

test('failed relay service result is cached without rerunning the handler', async () => {
  const signer = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  let serviceCalls = 0;
  const writerFeature = new MayhemFeature(writer.peer, {
    resultRetryMax: 1,
    async serviceHandler() {
      serviceCalls += 1;
      throw new Error('injected relay poison');
    },
  });
  writerFeature.key = 'mayhem';
  const responses = [];
  writer.peer.sidechannel = {
    started: true,
    verifyPayload: () => true,
    broadcast: (_channel, message) => {
      responses.push(message.response);
      return true;
    },
  };
  const value = signedServiceValue(signer.peer, 'stripe_checkout', stripeCheckoutValue());
  const requestId = serviceRequestIdFor('stripe_checkout', value);
  const payload = {
    from: providerKey,
    sig: `signed:${providerKey}`,
    message: {
      control: 'mayhem_service_request',
      version: 1,
      request_id: requestId,
      service: 'stripe_checkout',
      value,
    },
  };

  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);
  await writerFeature.handleSidechannelMessage(MAYHEM_RELAY_CHANNEL, payload);

  assert.equal(serviceCalls, 1);
  assert.equal(responses.length, 2);
  assert.equal(responses[0].ok, false);
  assert.match(responses[0].message, /injected relay poison/);
  assert.deepEqual(responses[1], responses[0]);
  await writerFeature.stop();
});

test('admin-writer RPC keeps the local append path', async () => {
  const writer = peerFor(adminKey, { writable: true });
  let submitCalls = 0;
  writer.peer.protocol.instance.features.mayhem = {
    async submit() {
      submitCalls += 1;
      return { status: 'applied', ok: true, result: { ok: true } };
    },
  };

  const result = await submitMayhemFeature(writer.peer, {
    feature: 'mayhem',
    key: 'admin/local',
    value: { op: 'admin_only' },
  });

  assert.equal(result.ok, true);
  assert.equal(result.relayed, undefined);
  assert.equal(submitCalls, 1);
  assert.equal(writer.flushes.length, 0);
});

test('admin writer diagnostics expose transition state without key material', () => {
  const writer = peerFor(adminKey, { writable: true });
  writer.peer.base.opened = true;
  writer.peer.base.isIndexer = true;
  writer.peer.base.signedLength = 12;
  writer.peer.base.length = 13;
  writer.peer.base.local = { length: 4 };
  writer.peer.base._caughtup = true;
  writer.peer.base._appending = [{ op: 'pending' }];
  writer.peer.base._appended = 3;
  writer.peer.base.localWriter = {
    isRemoved: false,
    isActiveIndexer: true,
    length: 4,
    available: 4,
    seenLength: 4,
    idle: () => true,
    flushed: () => true,
    core: {
      length: 4,
      writable: true,
      opened: true,
      core: { upgrading: false },
    },
  };
  writer.peer.base._applyState = {
    opened: true,
    applying: false,
    indexedLength: 12,
    isLocalIndexer: () => true,
    isLocalPendingIndexer: () => false,
    system: {
      indexers: [{ length: 4 }],
      pendingIndexers: [],
      indexerUpdate: false,
    },
    view: {
      core: {
        writable: true,
        opened: true,
        length: 10,
        contiguousLength: 10,
        signedLength: 9,
        core: { upgrading: false },
      },
    },
    views: [{
      name: 'view',
      mappedIndex: 0,
      length: 9,
      core: {
        writable: true,
        opened: true,
        length: 10,
        contiguousLength: 10,
        signedLength: 9,
        core: { upgrading: false },
      },
    }],
  };
  writer.peer.base.view = {
    core: {
      writable: false,
      opened: true,
      closing: false,
      length: 9,
      contiguousLength: 8,
      fork: 0,
      signedLength: 9,
      core: { upgrading: true },
    },
  };
  writer.peer.contract = { instance: { _mayhemApplyStage: 'rate:key:hash' } };

  const report = adminWriterDiagnostics(writer.peer);
  assert.equal(report.contract.apply_stage, 'rate:key:hash');
  assert.equal(report.base.writable, true);
  assert.equal(report.base.appending_count, 1);
  assert.equal(report.view.writable, false);
  assert.equal(report.view.contiguous_length, 8);
  assert.equal(report.view.upgrading, true);
  assert.equal(report.apply_state.view.writable, true);
  assert.equal(report.apply_state.view.contiguous_length, 10);
  assert.equal(report.apply_state.views[0].core_length, 10);
  assert.equal(report.local_writer.active_indexer, true);
  assert.deepEqual(report.apply_state.indexer_lengths, [4]);
  assert.doesNotMatch(JSON.stringify(report), new RegExp(adminKey));
});

test('Mayhem-owned RPC adapters expose canonical status and bounded prefix reads', async () => {
  const entries = [
    { key: 'price/a', value: { current: 1 } },
    { key: 'price/b', value: { current: 2 } },
  ];
  const peer = {
    wallet: { publicKey: adminKey },
    writerLocalKey: otherKey,
    config: {},
    base: {
      writable: true,
      isIndexer: true,
      key: b4a.from('11'.repeat(32), 'hex'),
      view: {
        core: { signedLength: 12, length: 13 },
        async get(key) {
          if (key === 'admin') return { value: adminKey };
          if (key === 'chat_status') return { value: 'enabled' };
          return null;
        },
        createReadStream({ gte, lt, limit }) {
          assert.equal(gte, 'price/');
          assert.equal(lt, 'price/\xff');
          assert.equal(limit, 3);
          return (async function* () {
            yield* entries;
          })();
        },
      },
    },
    msbClient: {
      bootstrapHex: '22'.repeat(32),
      networkId: 918,
      pubKeyHexToAddress: () => 'trac1admin',
      getSignedLength: () => 99,
      getConnectedValidatorsCount: () => 2,
    },
  };
  const status = await getMayhemStatus(peer, {
    subnetBootstrapHex: '33'.repeat(32),
    subnetChannelUtf8: '0000mayhem',
    peerDhtBootstrap: ['peer.example:1'],
    msbChannel: '0000msb',
    msbDhtBootstrap: ['msb.example:2'],
  });
  assert.equal(status.peer.subnetBootstrapHex, '33'.repeat(32));
  assert.equal(status.peer.subnetChannelUtf8, '0000mayhem');
  assert.equal(status.peer.admin, adminKey);
  assert.equal(status.msb.connectedValidators, 2);
  assert.deepEqual(status.msb.dhtBootstrap, ['msb.example:2']);

  assert.deepEqual(
    await getStatePrefix(peer, 'price/', { confirmed: false, limit: 2 }),
    {
      prefix: 'price/',
      confirmed: false,
      signed_length: 12,
      next_cursor: null,
      truncated: false,
      values: entries,
    }
  );
  await assert.rejects(
    getStatePrefix(peer, 'price/', { confirmed: false, limit: 1001 }),
    /integer from 1 to 1000/
  );
});

test('an admin-added cross-signing writer still relays participant features to the admin appender', async () => {
  const crossSigner = peerFor(otherKey, { writable: true });
  let appendCalls = 0;
  let relayCalls = 0;
  crossSigner.peer.protocol.instance.features.mayhem = {
    async append() {
      appendCalls += 1;
    },
    async relay(key, value) {
      relayCalls += 1;
      return { ok: true, relayed: true, key, value };
    },
  };

  const key = `consent/${otherKey}/1/rules-hash`;
  const result = await submitMayhemFeature(crossSigner.peer, {
    feature: 'mayhem',
    key,
    value: consentValue(otherKey),
  });

  assert.equal(result.ok, true);
  assert.equal(result.relayed, true);
  assert.equal(relayCalls, 1);
  assert.equal(appendCalls, 0);
});


test('financial error codes survive authenticated relay without private exception text', async t => {
  const participant = peerFor(providerKey);
  const writer = peerFor(adminKey, { writable: true });
  const pf = new MayhemFeature(participant.peer, { timeoutMs: 1000, retryMs: 100 });
  const wf = new MayhemFeature(writer.peer, { timeoutMs: 1000, retryMs: 100 });
  t.after(async () => { await pf.stop(); await wf.stop(); });
  pf.key = wf.key = 'mayhem';
  participant.peer.protocol.instance.features.mayhem = pf;
  writer.peer.protocol.instance.features.mayhem = wf;
  connect(participant.peer, pf, writer.peer, wf);
  connect(writer.peer, wf, participant.peer, pf);
  const { proxyFinancialError } = await import('../features/mayhem/proxy-financial-errors.js');
  let fault = proxyFinancialError('proxy_financial_pending', 'PRIVATE diagnostic path or customer content');
  wf._handleService = async service => {
    assert.equal(service, 'proxy_financial_state');
    throw fault;
  };
  const query = { accepted_terms: 'dd'.repeat(32), request_nonce: 'ee'.repeat(32) };
  await assert.rejects(pf.proxyFinancialState(query), error => {
    assert.equal(error.code, 'proxy_financial_pending');
    assert.doesNotMatch(error.message, /PRIVATE/);
    return true;
  });
  fault = new Error('PRIVATE invalid state or customer content');
  await assert.rejects(pf.proxyFinancialState(query), error => {
    assert.equal(error.code, 'proxy_financial_invalid');
    assert.doesNotMatch(error.message, /PRIVATE/);
    return true;
  });
  assert.equal(participant.appended.length, 0);
  assert.equal(writer.appended.length, 0);
});
