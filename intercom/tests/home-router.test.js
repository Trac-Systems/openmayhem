import test from 'node:test';
import assert from 'node:assert/strict';
import { swarmOptions } from 'trac-peer/src/config/config.js';
import {
  createMayhemMsbConfig, createMayhemPeerConfig, managedHomeRouter, MAYHEM_NETWORK_ENV,
} from '../src/network-config.js';

test('managed router mode uses a single explicit boolean for both networks', () => {
  assert.equal(managedHomeRouter({}), false);
  assert.equal(managedHomeRouter({ MAYHEM_HOME_ROUTER: '0' }), false);
  assert.equal(managedHomeRouter({ MAYHEM_HOME_ROUTER: '1' }), true);
  assert.throws(() => managedHomeRouter({ MAYHEM_HOME_ROUTER: 'invalid' }), /0 or 1/);
  const old = process.env.TRAC_HOME_ROUTER;
  try {
    for (const network of Object.values(MAYHEM_NETWORK_ENV)) {
      process.env.TRAC_HOME_ROUTER = '1';
      const normal = createMayhemMsbConfig(network);
      const normalPeer = createMayhemPeerConfig(network);
      assert.equal(normal.homeRouter, false);
      assert.equal(normalPeer.homeRouter, false);
      assert.deepEqual(swarmOptions(normalPeer), {});
      assert.equal(normal.randomPunchInterval, undefined);
      assert.equal(normal.deferRandomPunch, undefined);
      process.env.TRAC_HOME_ROUTER = '0';
      const options = { homeRouter: managedHomeRouter({ MAYHEM_HOME_ROUTER: '1' }) };
      const msb = createMayhemMsbConfig(network, options);
      const peer = createMayhemPeerConfig(network, options);
      assert.equal(msb.homeRouter, true);
      assert.equal(msb.maxPeers, 32);
      assert.equal(msb.maxParallel, 3);
      assert.equal(msb.randomPunchInterval, Infinity);
      assert.equal(msb.deferRandomPunch, true);
      assert.deepEqual(swarmOptions(peer), {
        maxPeers: 32, maxParallel: 3, randomPunchInterval: Infinity, deferRandomPunch: true,
      });
      assert.deepEqual(msb.bootstrap, normal.bootstrap);
      assert.deepEqual(peer.channel, normalPeer.channel);
      assert.equal(msb.hyperbeeCacheMaxEntries, 65_536);
    }
  } finally {
    if (old === undefined) delete process.env.TRAC_HOME_ROUTER;
    else process.env.TRAC_HOME_ROUTER = old;
  }
});

test('router profile keeps stricter MSB limits and isolated settlement store', () => {
  const config = createMayhemMsbConfig('mainnet', {
    homeRouter: true, storeName: 'isolated-test', maxPeers: 12, maxParallel: 1,
  });
  assert.equal(config.maxPeers, 12);
  assert.equal(config.maxParallel, 1);
  assert.equal(config.storeName, 'isolated-test');
});
