const artifactMaps = [
  'generation_execution_profiles',
  'vllm_execution_profiles',
  'vllm_execution_modes',
  'managed_execution_modes',
];

const isRecord = (value) => value && typeof value === 'object' && !Array.isArray(value);
const exactRoot = /^[0-9a-f]{64}$/;
const releaseVersion = /^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/;
const maxVersionComponent = (1n << 64n) - 1n;
const asciiLowercase = (value) => value.replace(/[A-Z]/g, (letter) => letter.toLowerCase());

function artifactRoots(model) {
  const artifacts = model?.artifacts;
  if (!isRecord(artifacts) || Object.keys(artifacts).length === 0) {
    throw new Error('catalog model extension has a model without artifacts');
  }
  return Object.values(artifacts).map((artifact) => {
    if (typeof artifact?.artifact_root !== 'string') {
      throw new Error('catalog model extension has an artifact without a root');
    }
    return artifact.artifact_root;
  });
}

// Operator audits inspect every supported release group. Signature checks use the wire bytes.
export function catalogModelRows(catalog) {
  if (!Array.isArray(catalog?.models)) throw new Error('catalog.models must be an array');
  const extensionModelIds = new Set();
  if (!Object.hasOwn(catalog, 'model_extensions')) return { models: catalog.models, extensionModelIds };

  const extension = catalog.model_extensions;
  if (!isRecord(extension) || Object.keys(extension).some((field) => !['schema_version', 'versions'].includes(field)) ||
      extension.schema_version !== 1 || !isRecord(extension.versions) || Object.keys(extension.versions).length === 0) {
    throw new Error('catalog model_extensions requires schema_version 1 and at least one version');
  }
  const models = [...catalog.models];
  const usedIds = new Set();
  const usedRoots = new Set();
  for (const model of models) {
    if (typeof model?.model_id !== 'string' || !model.model_id) {
      throw new Error('catalog model extension has a model without an ID');
    }
    usedIds.add(asciiLowercase(model.model_id));
    for (const root of artifactRoots(model)) usedRoots.add(root);
  }
  for (const field of artifactMaps) {
    if (!Object.hasOwn(catalog, field)) continue;
    if (!isRecord(catalog[field])) throw new Error(`catalog ${field} must be an object`);
    for (const root of Object.keys(catalog[field])) usedRoots.add(root);
  }
  for (const [version, group] of Object.entries(extension.versions)) {
    const match = releaseVersion.exec(version);
    const components = match?.[0] === version ? match.slice(1).map(BigInt) : null;
    if (!components || components.some((part) => part > maxVersionComponent) ||
        (components[0] === 0n && (components[1] < 2n || (components[1] === 2n && components[2] < 317n)))) {
      throw new Error(`catalog model extension version ${version} must name a release at or after 0.2.317`);
    }
    if (!isRecord(group) || Object.keys(group).some((field) => field !== 'models' && !artifactMaps.includes(field)) ||
        !Array.isArray(group.models) || group.models.length === 0) {
      throw new Error(`catalog model extension ${version} must contain models and known artifact maps`);
    }
    const groupRoots = new Set();
    for (const model of group.models) {
      const id = model?.model_id;
      if (typeof id !== 'string' || !id || model.min_app_version !== version) {
        throw new Error(`catalog model extension ${version} requires model IDs and matching min_app_version`);
      }
      const foldedId = asciiLowercase(id);
      if (usedIds.has(foldedId)) throw new Error(`catalog model extension duplicates model ID ${id}`);
      usedIds.add(foldedId);
      for (const root of artifactRoots(model)) {
        if (root.length !== 64 || !exactRoot.test(root) || usedRoots.has(root)) {
          throw new Error(`catalog model extension has an invalid or duplicate artifact root ${root}`);
        }
        usedRoots.add(root);
        groupRoots.add(root);
      }
      models.push(model);
      extensionModelIds.add(id);
    }
    for (const field of artifactMaps) {
      if (!Object.hasOwn(group, field)) continue;
      if (!isRecord(group[field]) || Object.keys(group[field]).some((root) => !groupRoots.has(root))) {
        throw new Error(`catalog model extension ${version} ${field} roots must belong to models in the same version`);
      }
    }
  }
  return { models, extensionModelIds };
}
