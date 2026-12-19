import test from "brittle";
import b4a from "b4a";
import fs from "fs/promises";
import os from "os";
import path from "path";
import { fileURLToPath } from "url";
import { TRAC_NETWORK_MSB_TESTNET1_PREFIX, WalletProvider, importFromFile } from "trac-wallet";
import { TRAC_NETWORK_TESTNET_ID } from "trac-crypto-api/constants.js";

import Wallet from "../../src/wallet.js";
import { createConfig, ENV } from "../../src/index.js";
import { mkdtempPortable, rmrfPortable } from "../helpers/tmpdir.js";

const MNEMONIC = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
const TESTNET_DERIVATION_PATH = `m/${TRAC_NETWORK_TESTNET_ID}'/0'/0'/0'`;

test("wallet: constructor options are forwarded to trac-wallet", async (t) => {
  const wallet = new Wallet({
    networkPrefix: TRAC_NETWORK_MSB_TESTNET1_PREFIX,
    derivationPath: TESTNET_DERIVATION_PATH,
    mnemonic: MNEMONIC,
  });
  await wallet.ready;

  const provider = new WalletProvider({ addressPrefix: TRAC_NETWORK_MSB_TESTNET1_PREFIX });
  const expected = await provider.fromMnemonic({
    mnemonic: MNEMONIC,
    derivationPath: TESTNET_DERIVATION_PATH,
  });

  t.is(wallet.address, expected.address);
  t.is(wallet.publicKey, b4a.toString(expected.publicKey, "hex"));
  t.is(wallet.secretKey, b4a.toString(expected.secretKey, "hex"));
  t.is(wallet.derivationPath, TESTNET_DERIVATION_PATH);
});

test("wallet: opens a 0.4.17 testnet keystore in place and preserves its identity", async (t) => {
  // Exported by 0.4.17 with the public test mnemonic above and a non-default path.
  const fixture = fileURLToPath(new URL('../fixtures/wallet-0417-testnet.json', import.meta.url));
  const dir = await mkdtempPortable(path.join(os.tmpdir(), 'trac-peer-wallet-'));
  t.teardown(() => rmrfPortable(dir));
  const keyFile = path.join(dir, 'keypair.json');
  const previous = await fs.readFile(fixture, 'utf8');
  await fs.writeFile(keyFile, previous);

  const networkPrefix = TRAC_NETWORK_MSB_TESTNET1_PREFIX;
  const wallet = new Wallet({ networkPrefix, derivationPath: TESTNET_DERIVATION_PATH });
  await wallet.initKeyPair(keyFile);
  const provider = new WalletProvider({ addressPrefix: networkPrefix });
  const expected = await provider.fromMnemonic({ mnemonic: MNEMONIC, derivationPath: `m/${TRAC_NETWORK_TESTNET_ID}'/0'/0'/7'` });
  const message = b4a.from('wallet compatibility');
  t.is(wallet.address, expected.address);
  t.is(wallet.publicKey, b4a.toString(expected.publicKey, 'hex'));
  t.is(wallet.secretKey, b4a.toString(expected.secretKey, 'hex'));
  t.is(wallet.sign(message), b4a.toString(expected.sign(message), 'hex'));
  t.ok(wallet.verify(expected.sign(message), message));
  t.is(await fs.readFile(keyFile, 'utf8'), previous);

  const exported = path.join(dir, 'exported.json');
  const password = b4a.from('fixture-password');
  wallet.exportToFile(exported, password);
  const restored = await importFromFile(exported, password);
  t.is(restored.address, expected.address);
  t.is(restored.derivationPath, expected.derivationPath);

  const newPassword = b4a.from('updated-fixture-password');
  wallet.exportToFile(exported, newPassword);
  t.is((await importFromFile(exported, newPassword)).address, expected.address);

  const invalid = '{"invalid":"key file"}';
  await fs.writeFile(keyFile, invalid);
  const unopened = new Wallet({ networkPrefix });
  await t.exception(() => unopened.initKeyPair(keyFile), /Could not decrypt keyfile/);
  t.is(unopened.publicKey, null);
  t.is(await fs.readFile(keyFile, 'utf8'), invalid);
});

test("config: TESTNET1 preset is exported and can be instantiated", async (t) => {
  t.is(ENV.TESTNET1, "testnet1");

  const config = createConfig(ENV.TESTNET1, {});

  t.is(config.storeName, "testnet");
  t.ok(b4a.isBuffer(config.channel));
  t.is(config.bootstrap, null);
});
