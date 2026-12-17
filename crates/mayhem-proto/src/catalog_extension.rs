//! Compatible views of the raw signed native catalog. Verification retains the original bytes.

use semver::Version;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

const MODEL_EXTENSIONS: &str = "model_extensions";
const FIRST_EXTENSION_READER: Version = Version::new(0, 2, 317);
const ROOT_MAPS: [&str; 4] = [
    "generation_execution_profiles",
    "vllm_execution_profiles",
    "vllm_execution_modes",
    "managed_execution_modes",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelExtensions {
    schema_version: u32,
    versions: BTreeMap<String, ModelExtension>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelExtension {
    models: Vec<Value>,
    #[serde(default)]
    generation_execution_profiles: BTreeMap<String, Value>,
    #[serde(default)]
    vllm_execution_profiles: BTreeMap<String, Value>,
    #[serde(default)]
    vllm_execution_modes: BTreeMap<String, Value>,
    #[serde(default)]
    managed_execution_modes: BTreeMap<String, Value>,
}

impl ModelExtension {
    fn root_maps(&self) -> impl Iterator<Item = (&'static str, &BTreeMap<String, Value>)> {
        ROOT_MAPS.into_iter().zip([
            &self.generation_execution_profiles,
            &self.vllm_execution_profiles,
            &self.vllm_execution_modes,
            &self.managed_execution_modes,
        ])
    }
}

#[derive(Default)]
struct ExtensionIndex {
    versions: BTreeMap<Version, ModelExtension>,
    model_versions: BTreeMap<String, Option<Version>>,
}

/// Project the catalog for one reader version, or project every model for authoring checks.
/// Callers performing authenticated reads must first verify the original catalog bytes.
pub fn project_catalog_models(
    mut catalog: Value,
    reader_version: Option<&Version>,
) -> Result<Value, String> {
    if catalog.get(MODEL_EXTENSIONS).is_none() {
        return Ok(catalog);
    }
    let index = index_extensions(&catalog)?;
    let root = catalog.as_object_mut().expect("validated catalog object");
    root.remove(MODEL_EXTENSIONS);
    for (version, extension) in index.versions {
        if reader_version.is_some_and(|reader| reader < &version) {
            continue;
        }
        for (field, entries) in extension
            .root_maps()
            .filter(|(_, entries)| !entries.is_empty())
        {
            root.entry(field.to_owned())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .expect("validated catalog map")
                .extend(
                    entries
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone())),
                );
        }
        root.get_mut("models")
            .and_then(Value::as_array_mut)
            .expect("validated catalog models")
            .extend(extension.models);
    }
    Ok(catalog)
}

/// Versions of catalog models outside the reader's view, for version gating ledger discoveries.
pub fn deferred_catalog_models(
    catalog: &Value,
    reader_version: &Version,
) -> Result<BTreeMap<String, String>, String> {
    if catalog.get(MODEL_EXTENSIONS).is_none() {
        return Ok(BTreeMap::new());
    }
    Ok(index_extensions(catalog)?
        .versions
        .into_iter()
        .filter(|(version, _)| version > reader_version)
        .flat_map(|(version, extension)| {
            extension.models.into_iter().map(move |model| {
                (
                    model_id(&model).expect("validated model ID").to_owned(),
                    version.to_string(),
                )
            })
        })
        .collect())
}

/// Keep every existing model in its original compatibility partition. The caller also checks
/// ordinary additive model and artifact-map rules using the projected full documents.
pub fn validate_catalog_extension_placement(base: &Value, candidate: &Value) -> Result<(), String> {
    validate_catalog_extension_upgrade(base, candidate, None)
}

/// An operator may move one existing extension to a newer reader after reviewing
/// the loss of that model on older readers. Root models, renames, different
/// weights, unused approvals and implicit moves are never covered.
pub fn validate_catalog_extension_upgrade(
    base: &Value,
    candidate: &Value,
    approved: Option<(&str, &Version)>,
) -> Result<(), String> {
    if approved.is_none()
        && base.get(MODEL_EXTENSIONS).is_none()
        && candidate.get(MODEL_EXTENSIONS).is_none()
    {
        return Ok(());
    }
    let base = index_extensions(base)?;
    let candidate = index_extensions(candidate)?;
    let mut used = false;
    for (id, version) in &base.model_versions {
        let Some(other) = candidate.model_versions.get(id) else {
            // The additive model check separately rejects removals.
            continue;
        };
        if version == other {
            continue;
        }
        if let (Some((name, target)), Some(from), Some(to)) = (approved, version, other) {
            if id == &name.to_ascii_lowercase() && to == target && from < to {
                let roots = |extension: &ModelExtension| -> Result<BTreeSet<String>, String> {
                    let model = extension
                        .models
                        .iter()
                        .find(|m| m["model_id"].as_str() == Some(name))
                        .ok_or_else(|| {
                            format!("extension upgrade requires exact model ID {name}")
                        })?;
                    Ok(artifact_roots(model)?.map(String::from).collect())
                };
                if roots(&base.versions[from])? != roots(&candidate.versions[to])? {
                    return Err(format!(
                        "extension upgrade must retain artifact roots for {name}"
                    ));
                }
                used = true;
                continue;
            }
        }
        return Err(format!(
            "catalog update cannot move {id} across model extension versions"
        ));
    }
    if approved.is_some() && !used {
        return Err("unused catalog extension upgrade approval".into());
    }
    Ok(())
}

fn index_extensions(catalog: &Value) -> Result<ExtensionIndex, String> {
    let base_models = catalog
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| "catalog with model extensions requires a models array".to_owned())?;
    let mut index = ExtensionIndex::default();
    let mut used_roots = BTreeSet::new();
    for model in base_models {
        let id = model_id(model)?;
        index
            .model_versions
            .entry(id.to_ascii_lowercase())
            .or_insert(None);
        used_roots.extend(artifact_roots(model)?.map(str::to_owned));
    }
    for field in ROOT_MAPS {
        if let Some(value) = catalog.get(field) {
            let map = value
                .as_object()
                .ok_or_else(|| format!("catalog {field} must be an object"))?;
            used_roots.extend(map.keys().cloned());
        }
    }

    let Some(raw) = catalog.get(MODEL_EXTENSIONS) else {
        return Ok(index);
    };
    let extension: ModelExtensions = serde_json::from_value(raw.clone())
        .map_err(|error| format!("invalid catalog model_extensions: {error}"))?;
    if extension.schema_version != 1 || extension.versions.is_empty() {
        return Err(
            "catalog model_extensions requires schema_version 1 and at least one version"
                .to_owned(),
        );
    }
    for (key, release) in extension.versions {
        let version = Version::parse(&key)
            .map_err(|error| format!("invalid catalog model extension version {key}: {error}"))?;
        if version < FIRST_EXTENSION_READER
            || version.to_string() != key
            || !version.pre.is_empty()
            || !version.build.is_empty()
        {
            return Err(format!(
                "catalog model extension version {key} must name a release at or after 0.2.317"
            ));
        }
        if release.models.is_empty() {
            return Err(format!("catalog model extension {version} has no models"));
        }
        let mut roots = BTreeSet::new();
        for model in &release.models {
            let id = model_id(model)?;
            if model.get("min_app_version").and_then(Value::as_str) != Some(key.as_str()) {
                return Err(format!("catalog model extension {version} model {id} requires matching min_app_version"));
            }
            if index
                .model_versions
                .insert(id.to_ascii_lowercase(), Some(version.clone()))
                .is_some()
            {
                return Err(format!("catalog model extension duplicates model ID {id}"));
            }
            for root in artifact_roots(model)? {
                if root.len() != 64
                    || !root
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return Err(format!(
                        "catalog model extension {version} model {id} has an invalid artifact root"
                    ));
                }
                if !used_roots.insert(root.to_owned()) {
                    return Err(format!(
                        "catalog model extension duplicates artifact root {root}"
                    ));
                }
                roots.insert(root);
            }
        }
        for (field, entries) in release.root_maps() {
            if let Some(root) = entries.keys().find(|root| !roots.contains(root.as_str())) {
                return Err(format!("catalog model extension {version} {field} root {root} must belong to a model in the same version"));
            }
        }
        index.versions.insert(version, release);
    }
    Ok(index)
}

fn model_id(model: &Value) -> Result<&str, String> {
    model
        .get("model_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "catalog model extension has a model without an ID".to_owned())
}

fn artifact_roots(model: &Value) -> Result<impl Iterator<Item = &str>, String> {
    let artifacts = model
        .get("artifacts")
        .and_then(Value::as_object)
        .filter(|artifacts| !artifacts.is_empty())
        .ok_or_else(|| "catalog model extension has a model without artifacts".to_owned())?;
    artifacts
        .values()
        .map(|artifact| {
            artifact
                .get("artifact_root")
                .and_then(Value::as_str)
                .ok_or_else(|| "catalog model extension has an artifact without a root".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Vec::into_iter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Value {
        let legacy_root = "a".repeat(64);
        let extension_root = "b".repeat(64);
        json!({
            "models": [{"model_id":"existing/model","artifacts":{"nvfp4":{"artifact_root":legacy_root}}}],
            "generation_execution_profiles": {(legacy_root): {"proof":"existing"}},
            "model_extensions": {"schema_version":1,"versions":{"0.2.317":{
                "models":[{"model_id":"new/model","min_app_version":"0.2.317","artifacts":{"nvfp4":{"artifact_root":extension_root}}}],
                "generation_execution_profiles": {(extension_root.clone()): {"proof":"has its own root"}},
                "managed_execution_modes": {(extension_root): {"mode":{"profile":"future reader type"}}}
            }}}
        })
    }

    #[test]
    fn older_views_preserve_models_and_proofs_and_newer_views_merge_the_extension() {
        let raw = fixture();
        for version in [Version::new(0, 2, 315), Version::new(0, 2, 316)] {
            let projected = project_catalog_models(raw.clone(), Some(&version)).unwrap();
            assert_eq!(projected["models"], raw["models"]);
            assert_eq!(
                projected["generation_execution_profiles"],
                raw["generation_execution_profiles"]
            );
            assert!(projected.get("managed_execution_modes").is_none());
            assert_eq!(
                deferred_catalog_models(&raw, &version).unwrap(),
                BTreeMap::from([("new/model".to_owned(), "0.2.317".to_owned())])
            );
        }
        let new_view = project_catalog_models(raw.clone(), Some(&Version::new(0, 2, 317))).unwrap();
        assert_eq!(new_view["models"].as_array().unwrap().len(), 2);
        assert_eq!(new_view["models"][0], raw["models"][0]);
        assert_eq!(new_view["models"][1]["model_id"], "new/model");
        assert_eq!(
            new_view["generation_execution_profiles"]["a".repeat(64)]["proof"],
            "existing"
        );
        assert!(new_view["managed_execution_modes"]
            .get("b".repeat(64))
            .is_some());
        assert_eq!(new_view, project_catalog_models(raw, None).unwrap());
    }

    #[test]
    fn collision_and_orphan_checks_apply_even_when_a_version_is_hidden() {
        let version = Version::new(0, 2, 316);
        let raw = fixture();
        for (pointer, value, expected) in [
            (
                "/model_extensions/versions/0.2.317/models/0/model_id",
                json!("EXISTING/MODEL"),
                "duplicates model ID",
            ),
            (
                "/model_extensions/versions/0.2.317/models/0/artifacts/nvfp4/artifact_root",
                json!("a".repeat(64)),
                "duplicates artifact root",
            ),
            (
                "/model_extensions/versions/0.2.317/models/0/min_app_version",
                json!("0.2.318"),
                "matching min_app_version",
            ),
            (
                "/model_extensions/versions/0.2.317/managed_execution_modes",
                json!({("a".repeat(64)): {}}),
                "must belong to a model in the same version",
            ),
        ] {
            let mut colliding = raw.clone();
            *colliding.pointer_mut(pointer).unwrap() = value;
            assert!(project_catalog_models(colliding, Some(&version))
                .unwrap_err()
                .contains(expected));
        }
    }

    #[test]
    fn append_only_checks_prevent_changing_an_existing_model_version() {
        let raw = fixture();
        let prior = raw["model_extensions"]["versions"]["0.2.317"].clone();
        let mut moved = raw.clone();
        moved["model_extensions"]["versions"] = json!({"0.2.318":prior});
        moved["model_extensions"]["versions"]["0.2.318"]["models"][0]["min_app_version"] =
            json!("0.2.318");
        assert!(validate_catalog_extension_placement(&raw, &moved)
            .unwrap_err()
            .contains("cannot move new/model"));
        assert!(validate_catalog_extension_placement(&moved, &raw)
            .unwrap_err()
            .contains("cannot move new/model"));
        let target = Version::new(0, 2, 318);
        let approved = Some(("new/model", &target));
        validate_catalog_extension_upgrade(&raw, &moved, approved).unwrap();
        assert!(validate_catalog_extension_upgrade(&raw, &raw, approved).is_err());
        assert!(validate_catalog_extension_upgrade(
            &moved,
            &raw,
            Some(("new/model", &Version::new(0, 2, 317)))
        )
        .is_err());
        assert!(
            validate_catalog_extension_upgrade(&raw, &moved, Some(("other/model", &target)))
                .is_err()
        );
        assert!(
            validate_catalog_extension_upgrade(&raw, &moved, Some(("New/Model", &target))).is_err()
        );
        assert!(validate_catalog_extension_upgrade(
            &raw,
            &moved,
            Some(("new/model", &Version::new(0, 2, 319)))
        )
        .is_err());
        let mut changed = moved.clone();
        let ext = &mut changed["model_extensions"]["versions"]["0.2.318"];
        ext["models"][0]["artifacts"]["nvfp4"]["artifact_root"] = json!("c".repeat(64));
        ext["managed_execution_modes"] = json!({});
        ext["generation_execution_profiles"] = json!({});
        assert!(validate_catalog_extension_upgrade(&raw, &changed, approved)
            .unwrap_err()
            .contains("retain artifact roots"));
    }
}
