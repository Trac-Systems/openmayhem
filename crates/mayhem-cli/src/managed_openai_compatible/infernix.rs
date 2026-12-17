//! The native Qwen4 Infernix binary, its embedded renderer, container libraries
//! and two weight volumes are all authenticated by the signed release.
use super::*;
use mayhem_proto::QWEN4_INFERNIX_MODEL_ID as MODEL;
use serde_json::Value;

pub(crate) const RUNTIME_ID: &str = "infernix-qwen4-gb10";
const BUILD: &str = "9891ac7-om1";
const REV: &str = "9891ac7ecd30036d21deca74bb98f2d304a616be";
const IMAGE: &str =
    "vllm/vllm-openai@sha256:d835af2c76ac370346ada7d8e8e61152fbf0a401b03f7732be3039fb49951d67";
const IMAGE_ID: &str = "sha256:b20a53a612d55298b1c4fe27af64c9e41216928120adce6166129fbd0cfb56a2";
const RECIPE: &[u8] = include_bytes!(
    "../../../../catalog/drafts/qwen4-35b-a3b-infernix/managed-runtime-recipe-v1.json"
);
// Keep the signed predecessor usable during an ordered catalog switch.
// Revision selection binds the recipe, binary, advertised checks and launch flags together.
const PREVIOUS_REV: &str = "90a49a5a0d329b6206ccd728e6a4f7e2a318bff6";
const PREVIOUS_RECIPE: &[u8] = include_bytes!(
    "../../../../catalog/drafts/qwen4-35b-a3b-infernix/managed-runtime-recipe-90a49a5.json"
);

fn profile(rev: &str) -> Option<(&'static str, &'static [u8])> {
    match rev {
        REV => Some((BUILD, RECIPE)),
        PREVIOUS_REV => Some(("90a49a5-om1", PREVIOUS_RECIPE)),
        _ => None,
    }
}

const MANIFEST: &[u8] =
    include_bytes!("../../../../catalog/drafts/qwen4-35b-a3b-infernix/snapshot-manifest.json");
const CONTEXT: u32 = 262_144;
const SERVER: &str = "/opt/infernix-serve";
const WEIGHTS: &str = "/model/Qwen4-35B-A3B-Uncensored-q8all-Infernix-00001-of-00001.infernix";
const NGRAM: &str = "/model/Qwen4-35B-A3B-Uncensored-nvfp4-Infernix.ngram";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binary {
    bytes: u64,
    sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Recipe {
    schema_version: u32,
    public_model_id: String,
    artifact: RecipeArtifact,
    container_image: String,
    build_revision: String,
    context: u32,
    max_concurrent: u32,
    server: Binary,
    kv_dtype: String,
    host_context_mib: u32,
    prefill_chunk: u32,
    reproducible: bool,
}

pub(crate) fn matches_server(rev: &str, size: u64, hash: &str) -> bool {
    let Some((_, template)) = profile(rev) else {
        return false;
    };
    size > 0
        && hash.len() == 64
        && serde_json::from_slice::<ManagedRuntimeRecipeV1>(template).is_ok_and(|recipe| {
            matches!(recipe, ManagedRuntimeRecipeV1::Gb10InfernixV1(r)
            if r.server.bytes == size && r.server.sha256 == hash)
        })
}

pub(crate) fn matches_catalog_binding(b: &mayhem_engine::OpenAiCompatibleRuntimeBinding) -> bool {
    let Some((build, template)) = profile(&b.runtime_revision) else {
        return false;
    };
    let guarded = b.runtime_revision == REV;
    b.served_model == MODEL
        && b.runtime_id == RUNTIME_ID
        && b.implementation == "infernix"
        && b.implementation_version == build
        && b.server_info_checks.get("/version").and_then(Value::as_str) == Some(build)
        && b.served_context == CONTEXT
        && b.model_snapshot_file_count == 4
        && b.snapshot_manifest_sha256 == sha256_bytes(MANIFEST)
        && IMAGE.split_once('@').map(|x| x.1) == Some(b.container_image_digest.as_str())
        && capacity::matches_recipe(template, b.max_concurrent, &b.runtime_recipe_sha256)
        && b.server_info_checks
            .get("/kv_cache_dtype")
            .and_then(Value::as_str)
            == Some("int8")
        && b.server_info_checks.get("/vision") == Some(&Value::Bool(true))
        && ["/content_guard", "/dry_configured"].iter().all(|key| {
            if guarded {
                b.server_info_checks.get(*key) == Some(&Value::Bool(true))
            } else {
                !b.server_info_checks.contains_key(*key)
            }
        })
        && b.server_info_checks
            .get("/speculation")
            .and_then(Value::as_str)
            == Some("mtp")
        && b.validate().is_ok()
}

impl Recipe {
    fn validate(&self, inputs: &ManagedRuntimeInputs<'_>) -> Result<()> {
        let (_, template) = profile(&self.build_revision)
            .ok_or_else(|| anyhow::anyhow!("unknown Infernix build"))?;
        ensure!(
            self.schema_version == 1
                && self.public_model_id == MODEL
                && inputs.public_model_id == MODEL
                && self.container_image == IMAGE
                && inputs.runtime_id == RUNTIME_ID
                && self.build_revision == inputs.runtime_revision
                && IMAGE.split_once('@').map(|x| x.1) == Some(inputs.container_image_digest)
                && matches_server(&self.build_revision, self.server.bytes, &self.server.sha256),
            "Infernix requires the reviewed Qwen4 engine and container"
        );
        let a = &self.artifact;
        ensure!(
            a.repo == inputs.artifact_repo
                && a.revision == inputs.artifact_revision
                && a.snapshot_manifest_sha256 == sha256_bytes(MANIFEST)
                && a.snapshot_manifest_sha256 == inputs.snapshot_manifest_sha256
                && a.snapshot_manifest_sidecar == inputs.snapshot_manifest_sidecar
                && a.file_count == 4
                && a.file_count == inputs.snapshot_file_count
                && a.total_bytes == inputs.snapshot_total_bytes,
            "Infernix must use the signed model and n-gram pair"
        );
        ensure!(
            self.context == CONTEXT
                && self.max_concurrent == inputs.max_concurrent
                && capacity::matches_recipe(template, inputs.max_concurrent, inputs.recipe_sha256),
            "Infernix context or session count differs from the signed recipe"
        );
        Ok(())
    }

    fn launch_args(&self) -> Result<Vec<String>> {
        ensure!(
            self.reproducible,
            "Infernix requires reproducible execution"
        );
        let kv = capacity::context_pool(self.context, self.max_concurrent)?;
        let mut args = [
            "--read-only",
            "--tmpfs=/tmp:rw,nosuid,nodev,size=512m",
            "--ulimit=memlock=-1:-1",
            "--env=INFERNIX_EXPERTS_ON_GPU=1",
            "--env=INFERNIX_DRAFT_EXPERT_PRUNE=0",
            "--env=INFERNIX_TMP_NGRAM_PARALLEL_GATHER=1",
            "--env=CUDA_CACHE_PATH=/tmp/cuda",
            "--entrypoint",
            SERVER,
            IMAGE_ID,
            WEIGHTS,
            "--model-id",
            &self.public_model_id,
            "--vision",
            "--reproducible",
            "--spec",
            "mtp",
            "--draft-tokens",
            "auto",
            "--lm-head-draft",
            "--ngram-volume",
            NGRAM,
            "--ngram-residency",
            "ram",
            "--ngram-cache-mib",
            "16384",
            "--ngram-draft-tokens",
            "31",
            "--ngram-min-match",
            "8",
            "--kv-dtype",
            &self.kv_dtype,
            "--prefill-chunk",
            &self.prefill_chunk.to_string(),
            "--kv-capacity",
            &kv.to_string(),
            "--max-context",
            &self.context.to_string(),
            "--max-concurrency",
            &self.max_concurrent.to_string(),
            "--default-max-tokens",
            "32768",
            "--temperature",
            "1.0",
            "--top-p",
            "0.95",
            "--min-p",
            "0.0",
            "--top-k",
            "20",
            "--preserve-thinking",
            "--tolerant-tool-calls",
            "--host-context-mib",
            &self.host_context_mib.to_string(),
            "--pending-timeout-ms",
            "300000",
            "--max-pending-requests",
            "32",
            "--ram-free-mib",
            "18432",
            "--host",
            "0.0.0.0",
            "--port",
            "8000",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        match self.build_revision.as_str() {
            REV => {
                let idx = args.iter().position(|v| v == "--kv-dtype").unwrap();
                args.splice(
                    idx..idx,
                    [
                        "--content-guard",
                        "stop",
                        "--dry-multiplier",
                        "0.8",
                        "--dry-base",
                        "1.75",
                        "--dry-allowed-length",
                        "3",
                        "--dry-penalty-last-n",
                        "64",
                    ]
                    .into_iter()
                    .map(str::to_owned),
                );
            }
            PREVIOUS_REV => {}
            _ => anyhow::bail!("unknown Infernix build"),
        }
        Ok(args)
    }
}

// Pin the arm64 config digest as well as the registry manifest. An offline
// Docker archive may preserve the former without the registry reference.
fn verify_image(docker: &Path) -> Result<()> {
    gb10::verify_docker(docker, &["29.2.1", "29.6.2"])?;
    let inspect = || {
        docker_text(
            docker,
            &[
                "image",
                "inspect",
                IMAGE_ID,
                "--format",
                "{{.Id}} {{.Os}} {{.Architecture}}",
            ],
        )
    };
    let identity = match inspect() {
        Ok(value) => value,
        Err(_) => {
            gb10::verify_registry_image(docker, IMAGE)?;
            inspect()?
        }
    };
    ensure!(
        identity.trim() == format!("{IMAGE_ID} linux arm64"),
        "unexpected Infernix base image"
    );
    Ok(())
}

fn install_binary(root: &Path, source: &Path, file: &Binary) -> Result<PathBuf> {
    let installed = root.join("infernix-serve");
    verify_file(source, file.bytes, &file.sha256)?;
    if verify_file(&installed, file.bytes, &file.sha256).is_err() {
        let tmp = root.join(format!("infernix-serve.{}.tmp", std::process::id()));
        let mut output = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        let result = (|| -> Result<()> {
            let count = std::io::copy(&mut File::open(source)?.take(file.bytes + 1), &mut output)?;
            ensure!(count == file.bytes, "incorrect Infernix binary size");
            output.sync_all()?;
            drop(output);
            verify_file(&tmp, file.bytes, &file.sha256)?;
            fs::rename(&tmp, &installed)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&installed, fs::Permissions::from_mode(0o500))?;
    }
    Ok(installed)
}

pub(super) fn prepare(
    inputs: ManagedRuntimeInputs<'_>,
    recipe: Recipe,
) -> Result<ManagedOpenAiRuntime> {
    recipe.validate(&inputs)?;
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "aarch64")),
        "Infernix GB10 requires Linux aarch64"
    );
    verify_image(inputs.docker)?;
    let root = inputs
        .home
        .join("runtime/managed/openai-compatible")
        .join(safe_component(inputs.enclave_id));
    fs::create_dir_all(&root)?;
    set_private_directory(&root)?;
    let lock = private_open(&root.join("lock"))?;
    lock.try_lock_exclusive()
        .context("Infernix engine already has an owner")?;
    reconcile_previous_runtime(inputs.docker, &root, &lock)?;
    let source = inputs
        .sidecars
        .get("infernix_server")
        .context("missing signed Infernix server")?;
    let installed = install_binary(&root, source, &recipe.server)?;
    let port = reserve_loopback_port()?;
    start_owned_runtime(&inputs, &root, lock, port, |name, labels| {
        let mut args = vec![
            "create".into(),
            "--name".into(),
            name.into(),
            "--restart=no".into(),
            "--init".into(),
            "--gpus=device=0".into(),
            "--ipc=private".into(),
            "--shm-size=1g".into(),
            "--pids-limit=1024".into(),
            "--log-driver=json-file".into(),
            "--log-opt=max-size=10m".into(),
            "--log-opt=max-file=3".into(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges:true".into(),
            format!("--memory={GB10_CONTAINER_MEMORY_BYTES}"),
            format!("--memory-swap={GB10_CONTAINER_MEMORY_BYTES}"),
            format!("--publish=127.0.0.1:{port}:8000"),
        ];
        args.extend(owned_container_identity_args(&root)?);
        args.extend(
            labels
                .iter()
                .map(|(key, value)| format!("--label={key}={value}")),
        );
        args.extend([
            "--mount".into(),
            mount_arg(inputs.snapshot_dir, "/model", true)?,
            "--mount".into(),
            mount_arg(&installed, SERVER, true)?,
        ]);
        args.extend(recipe.launch_args()?);
        Ok(args)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn recipe() -> Recipe {
        let ManagedRuntimeRecipeV1::Gb10InfernixV1(r) = serde_json::from_slice(RECIPE).unwrap()
        else {
            panic!("incorrect recipe")
        };
        r
    }

    #[test]
    fn independently_sized_slots_and_local_binary() {
        let mut recipe = recipe();
        for slots in [1, 2, 4] {
            recipe.max_concurrent = slots;
            let args = recipe.launch_args().unwrap();
            for (field, value) in [
                ("--max-concurrency", slots),
                ("--kv-capacity", CONTEXT * slots),
                ("--max-context", CONTEXT),
            ] {
                assert!(args
                    .windows(2)
                    .any(|p| p[0] == field && p[1] == value.to_string()));
            }
            assert!(args
                .windows(3)
                .any(|p| p == ["--entrypoint", SERVER, IMAGE_ID]));
            assert!(args.iter().any(|a| a == "--reproducible"));
            for pair in [
                ["--content-guard", "stop"],
                ["--dry-multiplier", "0.8"],
                ["--dry-base", "1.75"],
                ["--dry-allowed-length", "3"],
                ["--dry-penalty-last-n", "64"],
            ] {
                assert!(args.windows(2).any(|p| p == pair));
            }
            assert!(!args
                .iter()
                .any(|a| matches!(a.as_str(), "--fast-path" | "--restore-tool-reasoning")));
        }
        recipe.reproducible = false;
        assert!(recipe.launch_args().is_err());
        recipe.reproducible = true;
        recipe.max_concurrent = 0;
        assert!(recipe.launch_args().is_err());
    }

    #[test]
    fn catalog_rejects_mixed_models_or_truncated_pool() {
        let binding: mayhem_engine::OpenAiCompatibleRuntimeBinding =
            serde_json::from_slice(include_bytes!(
                "../../../../catalog/drafts/qwen4-35b-a3b-infernix/runtime-binding.bootstrap.json"
            ))
            .unwrap();
        assert!(matches_catalog_binding(&binding));
        for (key, bad) in [
            ("/kv_cache_dtype", json!("fp8")),
            ("/prefix_cache", json!(false)),
            ("/content_guard", json!(false)),
            ("/dry_configured", json!(false)),
            ("/speculation", json!("off")),
            ("/kv_tokens", json!(1)),
        ] {
            let mut altered = binding.clone();
            altered.server_info_checks.insert(key.into(), bad);
            assert!(!matches_catalog_binding(&altered));
        }
        let mut altered = binding.clone();
        altered.served_model = mayhem_proto::QWEN4_NATIVE_MODEL_ID.into();
        assert!(!matches_catalog_binding(&altered));
        altered = binding.clone();
        altered.max_concurrent = 3;
        assert!(!matches_catalog_binding(&altered));
        altered = binding;
        altered.runtime_recipe_sha256 = "0".repeat(64);
        assert!(!matches_catalog_binding(&altered));
    }

    #[test]
    fn predecessor_is_accepted_only_as_a_complete_profile() {
        let ManagedRuntimeRecipeV1::Gb10InfernixV1(old) =
            serde_json::from_slice(PREVIOUS_RECIPE).unwrap()
        else {
            panic!("recipe")
        };
        let mut binding: mayhem_engine::OpenAiCompatibleRuntimeBinding =
            serde_json::from_slice(include_bytes!(
                "../../../../catalog/drafts/qwen4-35b-a3b-infernix/runtime-binding.bootstrap.json"
            ))
            .unwrap();
        binding.runtime_revision = PREVIOUS_REV.to_owned();
        assert!(!matches_catalog_binding(&binding));
        binding.runtime_recipe_sha256 = sha256_bytes(PREVIOUS_RECIPE);
        binding.implementation_version = "90a49a5-om1".to_owned();
        binding
            .server_info_checks
            .insert("/version".to_owned(), json!("90a49a5-om1"));
        assert!(!matches_catalog_binding(&binding));
        binding.server_info_checks.remove("/content_guard");
        binding.server_info_checks.remove("/dry_configured");
        assert!(matches_catalog_binding(&binding));
        assert!(matches_server(
            PREVIOUS_REV,
            old.server.bytes,
            &old.server.sha256
        ));
        assert!(!matches_server(REV, old.server.bytes, &old.server.sha256));
        let current = recipe();
        assert!(!matches_server(
            PREVIOUS_REV,
            current.server.bytes,
            &current.server.sha256
        ));
        assert!(old
            .launch_args()
            .unwrap()
            .iter()
            .all(|s| !s.starts_with("--dry-") && s != "--content-guard"));
    }

    #[test]
    fn refuse_corrupt_binary_and_replace_only_the_private_copy() {
        let root = std::env::temp_dir().join(format!("mayhem-infernix-{}", random_hex(8).unwrap()));
        fs::create_dir(&root).unwrap();
        let file = root.join("sidecar");
        fs::write(&file, b"mock").unwrap();
        let binary = Binary {
            bytes: 4,
            sha256: sha256_bytes(b"mock"),
        };
        let path = install_binary(&root, &file, &binary).unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"xxxx").unwrap();
        install_binary(&root, &file, &binary).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"mock");
        fs::write(&file, b"nope").unwrap();
        assert!(install_binary(&root, &file, &binary).is_err());
        assert!(!matches_server(REV, 0, &"0".repeat(64)));
        fs::remove_dir_all(&root).unwrap();
    }
}
