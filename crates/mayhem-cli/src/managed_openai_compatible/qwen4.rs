//! Native NVFP4 Qwen4 serving on the GB10. The executable, checkpoint code and
//! serving settings are all bound before Core assumes ownership of the engine.
use super::*;

const IMAGE_REF: &str =
    "vllm/vllm-openai@sha256:d835af2c76ac370346ada7d8e8e61152fbf0a401b03f7732be3039fb49951d67";
const BUILD_REVISION: &str = "f247de72ba79b767ef778ec3b8ae042f77f56c13";
const REPO: &str = "kitaniai/Qwen4-35B-A3B-Uncensored-NVFP4";
const WEIGHT_REVISION: &str = "1f035c5491ca519bee0a4d1df515883cd082c9bc";
const SNAPSHOT_MANIFEST: &str = "3efe157eb8f06d5a597f94fe242a0d0955c0f8f681780b123951a69de4bc5adc";
const CONTEXT: u32 = 262_144;
const GPU_MEMORY_UTILIZATION: f64 = 0.42;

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
    batch_invariant: bool,
    gpu_memory_utilization: f64,
    enable_prompt_tokens_details: bool,
}

fn validate(inputs: &ManagedRuntimeInputs<'_>, recipe: &Recipe) -> Result<()> {
    ensure!(
        recipe.schema_version == 1 && recipe.public_model_id == inputs.public_model_id,
        "Qwen4 recipe must bind the catalog model"
    );
    ensure!(
        inputs.runtime_id == QWEN4_GB10_RUNTIME_ID
            && recipe.container_image == IMAGE_REF
            && recipe.build_revision == BUILD_REVISION
            && inputs.runtime_revision == BUILD_REVISION
            && IMAGE_REF.split_once('@').map(|(_, digest)| digest)
                == Some(inputs.container_image_digest),
        "Qwen4 recipe requires the pinned ARM64 runtime"
    );
    let a = &recipe.artifact;
    ensure!(
        a.repo == REPO
            && a.repo == inputs.artifact_repo
            && a.revision == WEIGHT_REVISION
            && a.revision == inputs.artifact_revision
            && a.snapshot_manifest_sha256 == SNAPSHOT_MANIFEST
            && a.snapshot_manifest_sha256 == inputs.snapshot_manifest_sha256
            && a.snapshot_manifest_sidecar == inputs.snapshot_manifest_sidecar
            && a.file_count == 32
            && a.file_count == inputs.snapshot_file_count
            && a.total_bytes == 46_920_509_618
            && a.total_bytes == inputs.snapshot_total_bytes,
        "Qwen4 snapshot must match the signed, reviewed checkpoint"
    );
    ensure!(
        capacity::matches_recipe(QWEN4_RECIPE, inputs.max_concurrent, inputs.recipe_sha256)
            && recipe.context == CONTEXT
            && recipe.max_concurrent == inputs.max_concurrent
            && recipe.batch_invariant == (recipe.max_concurrent > 1)
            && recipe.gpu_memory_utilization == GPU_MEMORY_UTILIZATION
            && recipe.enable_prompt_tokens_details,
        "Qwen4 requires a matching signed GB10 recipe and batch invariance for concurrent dispatch"
    );
    Ok(())
}

impl Recipe {
    fn launch_args(&self) -> Vec<String> {
        [
            "--env=HOME=/cache",
            "--env=XDG_CACHE_HOME=/cache",
            "--env=HF_HUB_OFFLINE=1",
            "--env=VLLM_NO_USAGE_STATS=1",
            "--env=VLLM_USE_RUST_FRONTEND=1",
            &format!(
                "--env=VLLM_BATCH_INVARIANT={}",
                u8::from(self.batch_invariant)
            ),
            IMAGE_REF,
            "/model",
            "--served-model-name",
            &self.public_model_id,
            "--trust-remote-code",
            "--enable-prefix-caching",
            "--enable-prompt-tokens-details",
            "--tensor-parallel-size",
            "1",
            "--disable-flashinfer-autotune",
            "--kv-cache-dtype",
            "fp8",
            "--enable-auto-tool-choice",
            "--tool-call-parser",
            "qwen4",
            "--reasoning-parser",
            "qwen4",
            "--engram-config",
            r#"{"disk_offload":true}"#,
            "--gpu-memory-utilization",
            &self.gpu_memory_utilization.to_string(),
            "--port",
            "8000",
            "--max-model-len",
            &self.context.to_string(),
            "--max-num-seqs",
            &self.max_concurrent.to_string(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }
}

pub(super) fn prepare(
    inputs: ManagedRuntimeInputs<'_>,
    recipe: Recipe,
) -> Result<ManagedOpenAiRuntime> {
    validate(&inputs, &recipe)?;
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "aarch64")),
        "Qwen4 GB10 requires Linux aarch64"
    );
    gb10::image_preflight(inputs.docker, IMAGE_REF)?;
    let root = inputs
        .home
        .join("runtime/managed/openai-compatible")
        .join(safe_component(inputs.enclave_id));
    fs::create_dir_all(&root)?;
    set_private_directory(&root)?;
    let lock = private_open(&root.join("lock"))?;
    lock.try_lock_exclusive()
        .context("Qwen4 engine already has an owner")?;
    reconcile_previous_runtime(inputs.docker, &root, &lock)?;
    let cache = root.join("cache");
    fs::create_dir_all(&cache)?;
    set_private_directory(&cache)?;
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
            "--shm-size=8g".into(),
            "--pids-limit=4096".into(),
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
            mount_arg(&cache, "/cache", false)?,
        ]);
        args.extend(recipe.launch_args());
        Ok(args)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECIPE: &[u8] = include_bytes!(
        "../../../../catalog/drafts/qwen4-35b-a3b-uncensored/managed-runtime-recipe-v1.json"
    );

    #[test]
    fn recipe_requires_exact_checkpoint_runtime_and_serving_limits() {
        assert_eq!(sha256_bytes(RECIPE), QWEN4_GB10_RECIPE_SHA256);
        let ManagedRuntimeRecipeV1::Gb10Qwen4VllmV1(mut recipe) =
            serde_json::from_slice(RECIPE).unwrap()
        else {
            panic!("expected a Qwen4 GB10 recipe");
        };
        let empty = BTreeMap::new();
        let path = Path::new("/fixture");
        let mut inputs = ManagedRuntimeInputs {
            home: path,
            docker: path,
            provider_id: "provider",
            enclave_id: "enclave",
            public_model_id: "KitaniAI/Qwen4-35B-A3B-Uncensored",
            artifact_repo: REPO,
            artifact_revision: WEIGHT_REVISION,
            snapshot_manifest_sidecar: "snapshot_manifest",
            snapshot_manifest_sha256: SNAPSHOT_MANIFEST,
            snapshot_file_count: 32,
            snapshot_total_bytes: 46_920_509_618,
            runtime_id: QWEN4_GB10_RUNTIME_ID,
            runtime_revision: BUILD_REVISION,
            container_image_digest: IMAGE_REF.split_once('@').unwrap().1,
            max_concurrent: 1,
            recipe_sha256: QWEN4_GB10_RECIPE_SHA256,
            recipe_path: path,
            snapshot_dir: path,
            sidecars: &empty,
        };
        validate(&inputs, &recipe).unwrap();
        let launch = recipe.launch_args();
        assert!(launch
            .iter()
            .any(|arg| arg == "--env=VLLM_BATCH_INVARIANT=0"));
        assert!(launch
            .iter()
            .any(|arg| arg == "--enable-prompt-tokens-details"));
        for expected in [
            ["--max-model-len", "262144"],
            ["--max-num-seqs", "1"],
            ["--gpu-memory-utilization", "0.42"],
        ] {
            assert!(launch.windows(2).any(|args| args == expected));
        }

        inputs.max_concurrent = 2;
        assert!(validate(&inputs, &recipe).is_err());
        recipe.max_concurrent = 2;
        assert!(validate(&inputs, &recipe).is_err());
        let mut qualified: serde_json::Value = serde_json::from_slice(RECIPE).unwrap();
        qualified["max_concurrent"] = 2.into();
        qualified["batch_invariant"] = true.into();
        let mut data = serde_json::to_vec_pretty(&qualified).unwrap();
        data.push(b'\n');
        let hash = sha256_bytes(&data);
        inputs.recipe_sha256 = &hash;
        assert!(validate(&inputs, &recipe).is_err());
        recipe.batch_invariant = true;
        validate(&inputs, &recipe).unwrap();
        inputs.recipe_sha256 = QWEN4_GB10_RECIPE_SHA256;
        inputs.max_concurrent = 1;
        recipe.max_concurrent = 1;
        recipe.batch_invariant = true;
        assert!(validate(&inputs, &recipe).is_err());
        recipe.batch_invariant = false;
        recipe.gpu_memory_utilization = 0.62;
        assert!(validate(&inputs, &recipe).is_err());
        recipe.gpu_memory_utilization = GPU_MEMORY_UTILIZATION;
        recipe.enable_prompt_tokens_details = false;
        assert!(validate(&inputs, &recipe).is_err());
        recipe.enable_prompt_tokens_details = true;
        inputs.recipe_sha256 = "stale";
        assert!(validate(&inputs, &recipe).is_err());
        inputs.recipe_sha256 = QWEN4_GB10_RECIPE_SHA256;
        recipe.context = CONTEXT * 2;
        assert!(validate(&inputs, &recipe).is_err());
        recipe.context = CONTEXT;
        inputs.runtime_id = "other";
        assert!(validate(&inputs, &recipe).is_err());
        inputs.runtime_id = QWEN4_GB10_RUNTIME_ID;
        inputs.snapshot_manifest_sha256 = "unpinned";
        assert!(validate(&inputs, &recipe).is_err());
    }

    #[test]
    fn stale_two_slot_recipe_cannot_enter_the_launcher() {
        let mut recipe: serde_json::Value = serde_json::from_slice(RECIPE).unwrap();
        recipe["max_concurrent"] = 2.into();
        let fields = recipe.as_object_mut().unwrap();
        fields.remove("batch_invariant");
        fields.remove("gpu_memory_utilization");
        fields.remove("enable_prompt_tokens_details");
        assert!(serde_json::from_value::<ManagedRuntimeRecipeV1>(recipe).is_err());
    }
}
