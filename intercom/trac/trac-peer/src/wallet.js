import fs from 'fs';
import path from 'path';
import process from 'process';
import readline from 'readline';
import b4a from 'b4a';
import { TRAC_NETWORK_MSB_MAINNET_PREFIX, WalletProvider, exportWallet, importFromFile } from 'trac-wallet';
import tracCryptoApi from 'trac-crypto-api';
import { ensureTextCodecs } from './textCodec.js';

function readLine(rl, prompt) {
    return new Promise((resolve, reject) => {
        const onLine = (line) => {
            rl.off('close', onClose);
            resolve(line.trim());
        };
        const onClose = () => {
            rl.off('line', onLine);
            reject(new Error('Wallet setup was closed'));
        };
        rl.once('line', onLine);
        rl.once('close', onClose);
        console.log(prompt);
    });
}

function keyFromHex(value, size, name) {
    try {
        const key = b4a.from(value, 'hex');
        if (key.length === size) return key;
    } catch {
        // Report the same error for invalid input and invalid key length.
    }
    throw new Error(`Invalid ${name} key format. Please provide a valid hex string`);
}

// MSB uses buffers while the public trac-peer wallet exposes hex strings.
export class PeerWallet {
    #addressPrefix;
    #derivationPath;
    #provider;
    #wallet = null;
    #readline = null;

    constructor({ networkPrefix, derivationPath, mnemonic } = {}) {
        this.#addressPrefix = networkPrefix || TRAC_NETWORK_MSB_MAINNET_PREFIX;
        this.#derivationPath = derivationPath || null;
        this.#provider = new WalletProvider({ addressPrefix: this.#addressPrefix });
        this.ready = mnemonic ? this.generateKeyPair(mnemonic, this.#derivationPath) : Promise.resolve();
    }

    get publicKey() { return this.#wallet?.publicKey ?? null; }
    get secretKey() { return this.#wallet?.secretKey ?? null; }
    get address() { return this.#wallet?.address ?? null; }
    get mnemonic() { return this.#wallet?.mnemonic ?? null; }
    get derivationPath() { return this.#derivationPath; }

    static async fromKeyPair(keyPair, networkPrefix) {
        if (!keyPair || typeof keyPair !== 'object') throw new Error('Keypair object is required');
        if (!b4a.isBuffer(keyPair.publicKey) || keyPair.publicKey.length !== tracCryptoApi.address.PUB_KEY_SIZE) {
            throw new Error('Invalid publicKey buffer');
        }
        if (!b4a.isBuffer(keyPair.secretKey) || keyPair.secretKey.length !== tracCryptoApi.address.PRIV_KEY_SIZE) {
            throw new Error('Invalid secretKey buffer');
        }
        const wallet = new PeerWallet({ networkPrefix });
        wallet.#wallet = await wallet.#provider.fromSecretKey(b4a.toString(keyPair.secretKey, 'hex'));
        if (!b4a.equals(wallet.publicKey, keyPair.publicKey)) {
            throw new Error('Public key does not match the secret key');
        }
        return wallet;
    }

    async generateKeyPair(mnemonic = null, derivationPath = null) {
        await ensureTextCodecs();
        derivationPath ??= undefined;
        this.#wallet = mnemonic
            ? await this.#provider.fromMnemonic({ mnemonic, derivationPath })
            : await this.#provider.generate({ derivationPath });
    }

    async importFromFile(filePath, password = null) {
        await ensureTextCodecs();
        // 1.0.x keystores do not contain the network prefix.
        const wallet = await importFromFile(filePath, password ?? undefined, this.#addressPrefix);
        if (wallet.addressPrefix !== this.#addressPrefix) {
            throw new Error(`Wallet file is for ${wallet.addressPrefix}, expected ${this.#addressPrefix}`);
        }
        this.#wallet = wallet;
    }

    exportToFile(filePath, password = null, { overwrite = true } = {}) {
        if (!filePath) throw new Error('File path is required');
        if (!this.#wallet) throw new Error('No key pair stored');
        if (!overwrite || !fs.existsSync(filePath)) {
            exportWallet(this.#wallet, filePath, password ?? undefined);
            return;
        }

        // Keep explicit saves to an existing path atomic and preserve its permissions.
        const destination = fs.realpathSync(filePath);
        const mode = fs.statSync(destination).mode & 0o777;
        const nonce = b4a.toString(PeerWallet.generateNonce(), 'hex');
        const temporaryDir = path.join(path.dirname(destination), `.keypair-${nonce}`);
        const temporaryFile = path.join(temporaryDir, 'keypair.json');
        fs.mkdirSync(temporaryDir, 0o700);
        try {
            exportWallet(this.#wallet, temporaryFile, password ?? undefined);
            fs.chmodSync(temporaryFile, mode);
            fs.renameSync(temporaryFile, destination);
        } finally {
            if (fs.existsSync(temporaryFile)) fs.unlinkSync(temporaryFile);
            fs.rmdirSync(temporaryDir);
        }
    }

    async initKeyPair(filePath, readlineInstance = null) {
        if (!filePath) throw new Error('File path is required');
        await this.ready;
        if (fs.existsSync(filePath)) return this.importFromFile(filePath);

        if (!this.#wallet) {
            if (globalThis.Pear?.config?.options?.type === 'desktop') {
                await this.generateKeyPair(null, this.derivationPath);
            } else {
                const imported = await this.#setupInteractive(readlineInstance);
                if (imported) return;
            }
        }

        fs.mkdirSync(path.dirname(filePath), { recursive: true });
        this.exportToFile(filePath, null, { overwrite: false });
    }

    async #setupInteractive(readlineInstance) {
        const rl = readlineInstance ?? readline.createInterface({ input: process.stdin, output: process.stdout });
        if (!readlineInstance) this.#readline = rl;
        try {
            while (true) {
                const choice = await readLine(rl, 'Key file was not found.\n[1] Generate new keypair\n[2] Restore from mnemonic\n[3] Import keypair from file');
                switch (choice) {
                    case '1':
                        await this.generateKeyPair(null, this.derivationPath);
                        console.log('This is your mnemonic. Back it up in a safe location.\n', this.mnemonic);
                        return false;
                    case '2': {
                        const mnemonic = this.sanitizeMnemonic(await readLine(rl, 'Enter your 12 or 24-word mnemonic:'));
                        if (!mnemonic) {
                            console.log('Invalid mnemonic. Please try again.');
                            continue;
                        }
                        await this.generateKeyPair(mnemonic, this.derivationPath);
                        return false;
                    }
                    case '3':
                        await this.importFromFile(await readLine(rl, 'Enter the path to the keypair file:'));
                        return true;
                    default:
                        console.log('Invalid choice. Please try again.');
                }
            }
        } finally {
            if (this.#readline === rl) await this.close();
        }
    }

    async close() {
        const rl = this.#readline;
        this.#readline = null;
        if (rl) await rl.close();
    }

    static sign(message, privateKey) { return tracCryptoApi.sign(message, privateKey); }

    sign(message, privateKey = this.#wallet?.secretKey) {
        if (!privateKey) return b4a.alloc(0);
        return PeerWallet.sign(message, privateKey);
    }

    static verify(signature, message, publicKey) {
        return b4a.isBuffer(signature) && signature.length === tracCryptoApi.signature.SIZE &&
            b4a.isBuffer(message) && message.length > 0 &&
            b4a.isBuffer(publicKey) && publicKey.length === tracCryptoApi.address.PUB_KEY_SIZE &&
            tracCryptoApi.signature.verify(signature, message, publicKey);
    }

    verify(signature, message, publicKey = this.publicKey) {
        return PeerWallet.verify(signature, message, publicKey);
    }

    static encodeBech32m(hrp, publicKey) { return tracCryptoApi.address.encode(hrp, publicKey); }

    static encodeBech32mSafe(hrp, publicKey) {
        try { return PeerWallet.encodeBech32m(hrp, publicKey); }
        catch { return null; }
    }

    static decodeBech32m(address) { return tracCryptoApi.address.decode(address); }

    static decodeBech32mSafe(address) {
        try { return PeerWallet.decodeBech32m(address); }
        catch { return null; }
    }

    static generateNonce() { return tracCryptoApi.nonce.generate(); }
    static blake3(message) { return tracCryptoApi.hash.blake3(message); }
    static blake3Safe(message) { return tracCryptoApi.hash.blake3Safe(message); }

    sanitizeMnemonic(mnemonic) { return tracCryptoApi.mnemonic.sanitize(mnemonic); }

    sanitizeDerivationPath(derivationPath) {
        if (typeof derivationPath !== 'string') return null;
        const trimmed = derivationPath.trim();
        return /^m(\/[0-9]+'?)+$/.test(trimmed) ? trimmed : null;
    }

    sanitizePublicKey(publicKey) {
        return keyFromHex(publicKey, tracCryptoApi.address.PUB_KEY_SIZE, 'public');
    }

    sanitizeSecretKey(secretKey) {
        return keyFromHex(secretKey, tracCryptoApi.address.PRIV_KEY_SIZE, 'secret');
    }
}

export default class Wallet extends PeerWallet {
    get publicKey() {
        const key = super.publicKey;
        return key ? b4a.toString(key, 'hex') : null;
    }

    get secretKey() {
        const key = super.secretKey;
        return key ? b4a.toString(key, 'hex') : null;
    }

    sign(message) {
        const msg = b4a.isBuffer(message) ? message : b4a.from(String(message));
        return b4a.toString(super.sign(msg), 'hex');
    }

    verify(signature, message, publicKey = this.publicKey) {
        const sig = b4a.isBuffer(signature) ? signature : b4a.from(String(signature), 'hex');
        const msg = b4a.isBuffer(message) ? message : b4a.from(String(message));
        const key = b4a.isBuffer(publicKey) ? publicKey : b4a.from(String(publicKey), 'hex');
        return PeerWallet.verify(sig, msg, key);
    }
}
