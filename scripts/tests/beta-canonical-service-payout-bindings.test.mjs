import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { blake3 } from '../../intercom/node_modules/@tracsystems/blake3/dist/wasm/blake3.mjs';
import { catalogEnclaveId } from '../catalog-enclave-id.mjs';

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const syntheticScript = path.join(repoRoot, 'scripts/beta-synthetic-metrics-smoke.mjs');
const auditScript = path.join(repoRoot, 'scripts/beta-canonical-service-audit.mjs');

function run(args) {
  return spawnSync(process.execPath, args, {
    cwd: repoRoot,
    encoding: 'utf8',
  });
}

test('canonical beta audit verifies native catalog extensions and provider-owned payout bindings', async () => {
  const tempRoot = path.join(repoRoot, '.mayhem-local');
  fs.mkdirSync(tempRoot, { recursive: true });
  const outDir = fs.mkdtempSync(path.join(tempRoot, 'canonical-payout-test-'));
  try {
    const rehearsal = run([
      syntheticScript,
      '--out-dir',
      outDir,
      '--tracker-recorded',
      '--json',
    ]);
    assert.equal(rehearsal.status, 0, rehearsal.stderr || rehearsal.stdout);
    const positive = JSON.parse(rehearsal.stdout);
    const acceptedAudit = JSON.parse(
      fs.readFileSync(positive.canonical_service_audit, 'utf8'),
    );
    assert.equal(acceptedAudit.canonical_service.provider_payout_bindings_verified, true);
    assert.equal(acceptedAudit.controls.provider_payout_bindings_permissionless, true);
    assert.equal(acceptedAudit.controls.provider_payout_bindings_ownership_verified, true);
    assert.equal(acceptedAudit.canonical_service.counts.provider_payout_bindings, 20);

    const snapshot = JSON.parse(fs.readFileSync(positive.contract_snapshot, 'utf8'));
    await assertVersionedCatalogReadback(outDir, snapshot, acceptedAudit.canonical_service);
    const bindingKey = Object.keys(snapshot)
      .find((key) => key.startsWith('payout/binding/'));
    assert.ok(bindingKey, 'synthetic snapshot must contain a payout binding');
    const provider = snapshot[bindingKey].provider;
    snapshot[bindingKey].provider_signature = '00'.repeat(64);
    const providerRecord = snapshot.providers.find((record) => record.provider === provider);
    providerRecord.payouts = {
      tnk: {
        method: 'tnk',
        addr: 'retired-admin-target',
        set_by: snapshot.admin,
        set_by_role: 'admin',
      },
    };
    const tamperedSnapshot = path.join(outDir, 'contract-state-tampered.json');
    fs.writeFileSync(tamperedSnapshot, `${JSON.stringify(snapshot, null, 2)}\n`);

    const rejected = run([
      auditScript,
      '--snapshot',
      tamperedSnapshot,
      '--catalog',
      path.join(outDir, 'catalog/models.json'),
      '--catalog-signature',
      path.join(outDir, 'catalog/signatures/models.json.sig'),
      '--catalog-key-dir',
      path.join(outDir, 'catalog/keys'),
      '--out',
      path.join(outDir, 'canonical-service-audit-tampered.json'),
      '--json',
    ]);
    assert.equal(rejected.status, 1, rejected.stderr);
    const report = JSON.parse(rejected.stdout);
    assert.equal(report.canonical_service.provider_payout_bindings_verified, false);
    assert.match(report.errors.join('\n'), /retired admin-set payout-target shape/);
    assert.match(report.errors.join('\n'), /provider_signature does not verify/);
  } finally {
    fs.rmSync(outDir, { recursive: true, force: true });
  }
});

async function assertVersionedCatalogReadback(outDir, baselineSnapshot, baselineAudit) {
  const catalog = JSON.parse(fs.readFileSync(path.join(outDir, 'catalog/models.json'), 'utf8'));
  const snapshot = structuredClone(baselineSnapshot);
  const sourceEnclave = snapshot.enclaves[0];
  const sourceModel = catalog.models.find((model) => model.model_id === sourceEnclave.model_id);
  const sourceArtifact = Object.values(sourceModel.artifacts).find(({ engine }) => engine === sourceEnclave.backend);
  const artifact = { ...sourceArtifact, artifact_root: '6e'.repeat(32) };
  const sidecar = {
    artifact_root: '6f'.repeat(32), artifact_root_kind: 'blake3_merkle_v1',
    source: artifact.source, path: 'virtual/runtime-recipe.json', weights_bytes: 64,
    source_sha256: '7f'.repeat(32),
  };
  artifact.sidecars = { runtime_recipe: sidecar };
  const modelId = 'test/native-readback';
  const minVersion = '0.2.317';
  catalog.model_extensions = { schema_version: 1, versions: { [minVersion]: {
    models: [{ model_id: modelId, min_app_version: minVersion, artifacts: { nvfp4: artifact } }],
  } } };

  const enclave = {
    ...sourceEnclave, model_id: modelId, artifact_root: artifact.artifact_root,
    artifact_sidecars: artifact.sidecars, providers: [],
  };
  enclave.enclave_id = catalogEnclaveId({
    adminPubkey: snapshot.admin, modelId, artifactRoot: artifact.artifact_root,
    artifactSidecarRoots: { runtime_recipe: sidecar.artifact_root }, manifestHash: enclave.manifest_hash,
  });
  snapshot.enclaves.push(enclave);

  const cacheDir = path.join(outDir, 'active-cache');
  fs.mkdirSync(cacheDir);
  const catalogPath = path.join(cacheDir, 'models.json');
  const catalogBytes = Buffer.from(JSON.stringify(catalog));
  fs.writeFileSync(catalogPath, catalogBytes);
  const { publicKey, privateKey } = crypto.generateKeyPairSync('ed25519');
  const keyId = 'versioned-test-catalog';
  const publicKeyHex = Buffer.from(publicKey.export({ format: 'der', type: 'spki' })).subarray(-32).toString('hex');
  fs.writeFileSync(path.join(cacheDir, `${keyId}.json`), JSON.stringify({
    key_id: keyId, alg: 'ed25519', status: 'active', public_key: publicKeyHex,
  }));
  const signaturePath = path.join(cacheDir, 'models.json.sig');
  fs.writeFileSync(signaturePath, JSON.stringify({
    schema_version: 1, alg: 'ed25519', signed_path: 'catalog/models.json', key_id: keyId,
    public_key: publicKeyHex, blake3: Buffer.from(await blake3(catalogBytes)).toString('hex'),
    sig: crypto.sign(null, catalogBytes, privateKey).toString('hex'),
  }));

  const snapshotPath = path.join(cacheDir, 'snapshot.json');
  const readback = () => {
    fs.writeFileSync(snapshotPath, JSON.stringify(snapshot));
    return run([auditScript, '--snapshot', snapshotPath, '--catalog', catalogPath,
      '--catalog-signature', signaturePath, '--catalog-key-dir', cacheDir,
      '--out', path.join(cacheDir, 'readback.json'), '--json']);
  };
  const accepted = readback();
  const acceptedReport = JSON.parse(accepted.stdout);
  assert.equal(accepted.status, 0, acceptedReport.errors.join('\n') || accepted.stderr);
  assert.equal(acceptedReport.canonical_service.admin_catalog_records_verified, true);
  assert.equal(acceptedReport.canonical_service.counts.catalog_models, baselineAudit.counts.catalog_models + 1);

  enclave.artifact_sidecars = { runtime_recipe: { ...sidecar, weights_bytes: 65 } };
  const rejectedSidecar = readback();
  assert.equal(rejectedSidecar.status, 1, rejectedSidecar.stderr);
  assert.match(JSON.parse(rejectedSidecar.stdout).errors.join('\n'), /sidecars are not present in the signed admin catalog/);

  enclave.artifact_sidecars = artifact.sidecars;
  enclave.enclave_id = Buffer.from(await blake3(Buffer.from(
    `${snapshot.admin}${modelId}${artifact.artifact_root}runtime_recipe${sidecar.artifact_root}${enclave.manifest_hash}`
  ))).toString('hex');
  const rejectedId = readback();
  assert.equal(rejectedId.status, 1, rejectedId.stderr);
  assert.match(JSON.parse(rejectedId.stdout).errors.join('\n'), /must equal derived catalog enclave id/);

  fs.appendFileSync(catalogPath, '\n');
  const rejectedBytes = readback();
  assert.equal(rejectedBytes.status, 1, rejectedBytes.stderr);
  const errors = JSON.parse(rejectedBytes.stdout).errors.join('\n');
  assert.match(errors, /catalog signature blake3 does not match catalog bytes/);
  assert.match(errors, /catalog signature verification failed/);
}
