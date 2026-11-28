import assert from 'node:assert/strict';
import { EventEmitter } from 'node:events';
import test from 'node:test';
import b4a from 'b4a';
import { Client } from 'blind-relay';
import Server from 'hyperdht/lib/server.js';
import InferenceRelay from '../features/inference-relay/index.js';

const localKey = '11'.repeat(32);
const relayKey = '33'.repeat(32);

// Runs HyperDHT's own server relay step through the feature, with a pairing that throws synchronously.
const relayPeer = () => {
  const swarm = new EventEmitter();
  const connect = (remotePublicKey) => {
    const connection = new EventEmitter();
    Object.assign(connection, {
      publicKey: b4a.alloc(32, 1), remotePublicKey, userData: null, rawStream: {},
      destroyed: false, write: () => true, setKeepAlive() {},
      destroy() {
        if (this.destroyed) return;
        this.destroyed = true;
        this.emit('close');
      },
    });
    return connection;
  };
  const dht = { connect, stats: { relaying: { attempts: 0, successes: 0, aborts: 0 } } };
  const server = Object.assign(Object.create(Server.prototype), new EventEmitter(), {
    dht, relayKeepAlive: 5000, firewall: () => false,
  });
  Object.assign(swarm, {
    keyPair: { publicKey: b4a.from(localKey, 'hex') }, dht, server, connections: new Set(),
    peers: new Map(), relayThrough: null,
  });
  return { wallet: { publicKey: localKey }, swarm, directSession: { sessions: new Map() } };
};

const relayRequest = { relayThrough: { publicKey: b4a.from(relayKey, 'hex'), token: b4a.alloc(32, 9) } };

for (const message of ['CHANNEL_DESTROYED', 'ALREADY_PAIRING']) {
  test(`an inbound relay pairing that throws ${message} is dropped without a late timeout exit`, async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    t.mock.method(Client.prototype, 'pair', () => { throw new Error(message); });
    const peer = relayPeer();
    const relay = new InferenceRelay(peer, { relays: [relayKey] });
    await relay.start();
    t.after(() => relay.stop());
    let destroyedWith = null;
    const handshake = { rawStream: { destroy(error) { destroyedWith = error; } }, relayPaired: false };
    peer.swarm.server._relayConnection(handshake, null, relayRequest, null);
    assert.equal(handshake.relayTimeout, null);
    assert.equal(handshake.relaySocket, null);
    assert.equal(destroyedWith?.message, message);
    assert.equal(relay.inboundRelayStreams.has(handshake.rawStream), false);
    assert.equal(relay.counters.relay_setup_failures, 1);
    t.mock.timers.tick(16_000); // HyperDHT's relay timeout would fire here and exit the process.
  });
}

test('without the feature the same pairing failure leaves the HyperDHT timeout armed', (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  t.mock.method(Client.prototype, 'pair', () => { throw new Error('CHANNEL_DESTROYED'); });
  const { swarm } = relayPeer();
  const handshake = { rawStream: { destroy() {} }, relayPaired: false };
  assert.throws(() => swarm.server._relayConnection(handshake, null, relayRequest, null));
  assert.throws(() => t.mock.timers.tick(16_000), ReferenceError);
});
