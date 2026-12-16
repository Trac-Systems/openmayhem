//! Core-owned llama-server for the qualified DeepSeek IQ2_XXS snapshot.
use super::*;
use crate::OpenAiCompatibleSnapshotManifest;

pub(crate) use mayhem_proto::DEEPSEEK_V41_NATIVE_MODEL_ID as MODEL_ID;
pub(crate) const CHAT_TEMPLATE: &str = "deepseek-v4.1";
pub(crate) const RUNTIME_ID: &str = "llama-cpp-deepseek-v41-rtx";
const IMAGE_REF: &str =
    "ghcr.io/ggml-org/llama.cpp@sha256:a40a63f3714fb74a3a1fc9b95d78bf96560fc7c56e90b7ec2f29f5e358e8bbe3";
const BUILD_REVISION: &str = "f7c9e791ea1695e3c3ae5912e387d707d37284d3";
const BUILD_INFO: &str = "b13151-f7c9e791e";
#[cfg(test)]
const RECIPE_SHA256: &str = "495bf089d8f4b34602d417193f99dbd783f72c576358441cb0620e3a3e8f8eb6";
const SERVER_LIBRARY_DIGEST: &str = "0c46be987b08e428c81ec1253c4ef573f70e206df2f756bedc1b61f9b9a32a94";
const INFERENCE_LIBRARY_DIGEST: &str = "0ea64771f2fe8c3ca37b166654930ca2eb9c0cf80a003616db847e2fa214b3e6";
const INFERENCE_LIBRARY_BYTES: u64 = 6_301_096;
const SERVER_LIBRARY_BYTES: u64 = 5_004_576;
const SERVER_LIBRARY_SIDECAR: &str = "server_library";
const REPO: &str = "ISTA-DASLab/DeepSeek-V4.1-Flash-1017-GSQ-RCO-GGUF";
const REVISION: &str = "65d53bc8be65123e255ff02f3ded958b6dbf54fd";
const SNAPSHOT_SIDECAR: &str = "snapshot_manifest";
const SNAPSHOT_SHA256: &str = "1e046e8876f9c9092cbba0eb78093bd7d193c6df4100d67417a19c203f5c97c0";
const SNAPSHOT_FILE_COUNT: u32 = 7;
const SNAPSHOT_BYTES: u64 = 249_806_466_016;
const MODEL_FILE: &str = "DeepSeek-V4.1-Flash-1017-GSQ-RCO-IQ2_XXS-00001-of-00006.gguf";
const PROJECTOR_FILE: &str = "mmproj-DeepSeek-V4.1-Flash-1017-BF16.gguf";
const CONTEXT: u32 = 262_144;

const FIT_TARGET_MIB: u32 = 4_608;
const MEMORY_BYTES: u64 = 112 * 1024 * 1024 * 1024;
const SERVER_PORT: &str = "8080";

struct Snapshot {
    repo: &'static str,
    revision: &'static str,
    recipe: &'static [u8],
    manifest_sha256: &'static str,
    files: u32,
    bytes: u64,
    model: &'static str,
    projector: &'static str,
}

fn snapshot(id: &str) -> Option<Snapshot> {
    match id {
        MODEL_ID => Some(Snapshot {
            repo: REPO,
            revision: REVISION,
            recipe: include_bytes!("../../../../catalog/drafts/deepseek-v4.1-flash-1017-iq2-xxs/managed-runtime-recipe-v1.json"),
            manifest_sha256: SNAPSHOT_SHA256,
            files: SNAPSHOT_FILE_COUNT,
            bytes: SNAPSHOT_BYTES,
            model: MODEL_FILE,
            projector: PROJECTOR_FILE,
        }),
        mayhem_proto::DEEPSEEK_V41_1214_NATIVE_MODEL_ID => Some(Snapshot {
            repo: "AtomicChat/DeepSeek-V4.1-Flash-1214-GSQ-RCO-GGUF",
            revision: "253fc5128d161f8824a2f3a52f7335dfdf71685f",
            recipe: include_bytes!("../../../../catalog/drafts/deepseek-v4.1-flash-1214-iq2-xxs/managed-runtime-recipe-v1.json"),
            manifest_sha256: "8b73a426d0390428212c104520b752dce9f114018d0af5726fff0177831651b5",
            files: 8,
            bytes: 249_963_750_848,
            model: "DeepSeek-V4.1-Flash-1214-GSQ-RCO-IQ2_XXS-00001-of-00007.gguf",
            projector: "mmproj-DeepSeek-V4.1-Flash-1214-BF16.gguf",
        }),
        _ => None,
    }
}

pub(crate) fn matches_catalog_binding(binding: &mayhem_engine::OpenAiCompatibleRuntimeBinding) -> bool {
    let Some(profile) = snapshot(&binding.served_model) else {
        return false;
    };
    binding.runtime_id == RUNTIME_ID
        && binding.implementation == "llama.cpp"
        && binding.implementation_version == BUILD_INFO
        && binding.runtime_revision == BUILD_REVISION
        && IMAGE_REF.split_once('@').map(|(_, digest)| digest) == Some(binding.container_image_digest.as_str())
        && binding.snapshot_manifest_sha256 == profile.manifest_sha256
        && binding.model_snapshot_file_count == profile.files
        && capacity::matches_recipe(profile.recipe, binding.max_concurrent, &binding.runtime_recipe_sha256)
        && binding.served_context == CONTEXT
        && binding.native_context == 1_048_576
        && ["image", "prefix_cache", "tools", "streaming"].iter().all(|cap| binding.capabilities.contains(*cap))
        && binding.server_info_checks.get("/modalities/vision") == Some(&serde_json::Value::Bool(true))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Recipe {
    schema_version: u32,
    public_model_id: String,
    artifact: RecipeArtifact,
    runtime_id: String,
    container_image: String,
    build_revision: String,
    build_info: String,
    server_library_sha256: String,
    inference_library_sha256: String,
    model_file: String,
    projector_file: String,
    context: u32,
    max_concurrent: u32,
    fit_target_mib: u32,
    memory_bytes: u64,
    memory_swap_bytes: u64,
}

impl Recipe {
    fn validate(&self, inputs: &ManagedRuntimeInputs<'_>) -> Result<()> {
        let profile = snapshot(inputs.public_model_id).context("unknown DeepSeek snapshot")?;
        ensure!(
            self.schema_version == 1
                && capacity::matches_recipe(profile.recipe, inputs.max_concurrent, inputs.recipe_sha256)
                && self.public_model_id == inputs.public_model_id,
            "DeepSeek recipe must bind the exact signed public model ID"
        );
        ensure!(
            self.runtime_id == RUNTIME_ID
                && inputs.runtime_id == RUNTIME_ID
                && self.container_image == IMAGE_REF
                && self.build_revision == BUILD_REVISION
                && self.build_info == BUILD_INFO
                && inputs.runtime_revision == BUILD_REVISION
                && IMAGE_REF.split_once('@').map(|(_, digest)| digest)
                    == Some(inputs.container_image_digest),
            "DeepSeek recipe requires the pinned Linux amd64 llama.cpp build"
        );
        let a = &self.artifact;
        ensure!(
            a.repo == profile.repo
                && inputs.artifact_repo == profile.repo
                && a.revision == profile.revision
                && inputs.artifact_revision == profile.revision
                && a.snapshot_manifest_sidecar == SNAPSHOT_SIDECAR
                && inputs.snapshot_manifest_sidecar == SNAPSHOT_SIDECAR
                && a.snapshot_manifest_sha256 == profile.manifest_sha256
                && inputs.snapshot_manifest_sha256 == profile.manifest_sha256
                && a.file_count == profile.files
                && inputs.snapshot_file_count == profile.files
                && a.total_bytes == profile.bytes
                && inputs.snapshot_total_bytes == profile.bytes
                && self.model_file == profile.model
                && self.projector_file == profile.projector,
            "DeepSeek recipe requires the signed IQ2_XXS snapshot and BF16 projector"
        );
        ensure!(
            self.server_library_sha256 == SERVER_LIBRARY_DIGEST
                && self.inference_library_sha256 == INFERENCE_LIBRARY_DIGEST
                && self.context == CONTEXT
                && self.max_concurrent == inputs.max_concurrent
                && self.fit_target_mib == FIT_TARGET_MIB
                && self.memory_bytes == MEMORY_BYTES
                && self.memory_swap_bytes == MEMORY_BYTES,
            "DeepSeek recipe requires its exact per-slot context, fit and memory limits"
        );
        Ok(())
    }

    fn create_args(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
        root: &Path,
        snapshot_dir: &Path,
        server_library: &Path,
        inference_library: &Path,
        port: u16,
    ) -> Result<Vec<String>> {
        let model_dir = format!("/model/{}", self.public_model_id);
        let mut args = vec![
            "create".into(),
            "--name".into(),
            name.into(),
            "--platform=linux/amd64".into(),
            "--pull=never".into(),
            "--restart=no".into(),
            "--init".into(),
            "--gpus=device=0".into(),
            "--ipc=private".into(),
            "--network=bridge".into(),
            "--read-only".into(),
            "--tmpfs=/tmp:rw,noexec,nosuid,nodev,size=64m,mode=1777".into(),
            "--pids-limit=4096".into(),
            "--log-driver=json-file".into(),
            "--log-opt=max-size=10m".into(),
            "--log-opt=max-file=3".into(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges:true".into(),
            "--env=XDG_CACHE_HOME=/tmp".into(),
            "--env=NVIDIA_DRIVER_CAPABILITIES=compute,utility".into(),
            format!("--memory={}", self.memory_bytes),
            format!("--memory-swap={}", self.memory_swap_bytes),
            format!("--publish=127.0.0.1:{port}:{SERVER_PORT}"),
        ];
        args.extend(owned_container_identity_args(root)?);
        args.extend(
            labels
                .iter()
                .map(|(key, value)| format!("--label={key}={value}")),
        );
        args.extend([
            "--mount".into(),
            format!(
                "{},bind-recursive=disabled",
                mount_arg(snapshot_dir, &model_dir, true)?
            ),
            "--mount".into(),
            mount_arg(server_library, "/app/libllama-server-impl.so", true)?,
            "--mount".into(),
            mount_arg(inference_library, "/app/libllama.so.1.1.1", true)?,
            "--entrypoint=/app/llama-server".into(),
            self.container_image.clone(),
            "--host".into(),
            "0.0.0.0".into(), // Private container namespace. Docker publishes only host loopback.
            "--port".into(),
            SERVER_PORT.into(),
            "--alias".into(),
            self.public_model_id.clone(),
            "--model".into(),
            format!("{model_dir}/{}", self.model_file),
            "--mmproj".into(),
            format!("{model_dir}/{}", self.projector_file),
            "--ctx-size".into(),
            capacity::context_pool(self.context, self.max_concurrent)?.to_string(),
            "--parallel".into(),
            self.max_concurrent.to_string(),
            "--fit".into(),
            "on".into(),
            "--fit-target".into(),
            self.fit_target_mib.to_string(),
            "--jinja".into(),
            "--temp".into(),
            "1.0".into(),
            "--top-p".into(),
            "1.0".into(),
            "--cache-prompt".into(),
            "--metrics".into(),
            "--no-context-shift".into(),
            "--offline".into(),
            "--no-slots".into(),
            "--no-ui".into(),
            "--no-agent".into(),
        ]);
        Ok(args)
    }
}

pub(super) fn prepare(
    inputs: ManagedRuntimeInputs<'_>,
    recipe: Recipe,
) -> Result<ManagedOpenAiRuntime> {
    recipe.validate(&inputs)?;
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "DeepSeek RTX requires Linux x86_64"
    );
    let manifest = read_snapshot_manifest(&inputs)?;
    verify_snapshot_layout(inputs.snapshot_dir, &manifest)?;
    let root = inputs
        .home
        .join("runtime/managed/openai-compatible")
        .join(safe_component(inputs.enclave_id));
    fs::create_dir_all(&root)?;
    ensure!(
        fs::symlink_metadata(&root)?.is_dir()
            && root
                .canonicalize()?
                .starts_with(inputs.home.canonicalize()?),
        "DeepSeek managed runtime directory must be contained in the Core home"
    );
    set_private_directory(&root)?;
    ensure!(
        !owned_container_user_arg(&root)?.starts_with("--user=0:"),
        "DeepSeek runtime requires a non-root Core owner"
    );
    let lock_path = root.join("lock");
    if let Ok(metadata) = fs::symlink_metadata(&lock_path) {
        ensure!(
            metadata.is_file(),
            "DeepSeek managed lock must be a regular file"
        );
    }
    let lock = private_open(&lock_path)?;
    lock.try_lock_exclusive()
        .context("DeepSeek runtime already has a Core owner")?;
    docker_preflight(inputs.docker)?;
    reconcile_previous_runtime(inputs.docker, &root, &lock)?;
    let server_library = inputs.sidecars.get(SERVER_LIBRARY_SIDECAR)
        .context("DeepSeek native server sidecar missing")?;
    verify_file(server_library, SERVER_LIBRARY_BYTES, SERVER_LIBRARY_DIGEST)?;
    let inference_library = inputs.sidecars.get("inference_library")
        .context("DeepSeek inference library sidecar missing")?;
    verify_file(inference_library, INFERENCE_LIBRARY_BYTES, INFERENCE_LIBRARY_DIGEST)?;
    let port = reserve_loopback_port()?;
    start_owned_runtime(&inputs, &root, lock, port, |name, labels| {
        recipe.create_args(name, labels, &root, inputs.snapshot_dir, server_library, inference_library, port)
    })
}

fn read_snapshot_manifest(
    inputs: &ManagedRuntimeInputs<'_>,
) -> Result<OpenAiCompatibleSnapshotManifest> {
    let profile = snapshot(inputs.public_model_id).context("unknown DeepSeek snapshot")?;
    const MANIFEST_MAX_BYTES: u64 = 4096;
    let path = inputs
        .sidecars
        .get(SNAPSHOT_SIDECAR)
        .context("DeepSeek snapshot manifest sidecar is missing")?;
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "DeepSeek snapshot manifest sidecar must be a regular file"
    );
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MANIFEST_MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MANIFEST_MAX_BYTES && sha256_bytes(&bytes) == profile.manifest_sha256,
        "DeepSeek snapshot manifest differs from the signed IQ2_XXS snapshot"
    );
    serde_json::from_slice(&bytes).context("parsing pinned DeepSeek snapshot manifest")
}

fn verify_snapshot_layout(root: &Path, manifest: &OpenAiCompatibleSnapshotManifest) -> Result<()> {
    ensure!(
        fs::symlink_metadata(root)?.is_dir(),
        "DeepSeek snapshot root must be a directory"
    );
    // Both CLI entry points verify the full snapshot hashes before launch. Check
    // the bind source again for missing, replaced, and extraneous entries.
    let mut expected: BTreeMap<_, _> = manifest
        .files
        .iter()
        .map(|file| (std::ffi::OsStr::new(&file.path), file.size))
        .collect();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let size = expected.remove(name.as_os_str()).with_context(|| {
            format!(
                "unexpected DeepSeek snapshot entry {}",
                entry.path().display()
            )
        })?;
        let metadata = fs::symlink_metadata(entry.path())?;
        ensure!(
            metadata.is_file() && metadata.len() == size,
            "DeepSeek snapshot entry {} has the wrong type or size",
            entry.path().display()
        );
    }
    ensure!(
        expected.is_empty(),
        "DeepSeek snapshot is missing signed files"
    );
    Ok(())
}

fn docker_preflight(docker: &Path) -> Result<()> {
    // DOCKER_CONTEXT takes precedence over DOCKER_HOST when both are set.
    let endpoint = match std::env::var_os("DOCKER_HOST").filter(|host| !host.is_empty()) {
        Some(host)
            if std::env::var_os("DOCKER_CONTEXT").is_none_or(|context| context.is_empty()) =>
        {
            host.into_string()
                .map_err(|_| anyhow::anyhow!("invalid Docker endpoint"))?
        }
        _ => docker_text(
            docker,
            &[
                "context",
                "inspect",
                "--format",
                "{{.Endpoints.docker.Host}}",
            ],
        )?,
    };
    ensure!(
        endpoint.trim().starts_with("unix:///"),
        "DeepSeek runtime requires a local Docker Unix socket"
    );
    let version = docker_text(docker, &["version", "--format", "{{.Server.Version}}"])?;
    // Docker 28 fixed the exposure of localhost publishes to neighboring hosts.
    ensure!(
        semver::Version::parse(version.trim())? >= semver::Version::new(28, 0, 0),
        "DeepSeek loopback publication requires Docker Engine 28.0.0 or newer"
    );
    let info: serde_json::Value =
        serde_json::from_str(&docker_text(docker, &["info", "--format", "{{json .}}"])?)?;
    ensure!(
        info["OSType"] == "linux"
            && info["Architecture"] == "x86_64"
            && info["CgroupVersion"] == "2"
            && info["MemoryLimit"] == true
            && info["SwapLimit"] == true
            && info["SecurityOptions"].as_array().is_some_and(|options| {
                options.iter().any(|option| option.as_str() == Some("name=seccomp,profile=builtin"))
            }),
        "DeepSeek requires Linux amd64 Docker with cgroup v2 memory/swap limits and built-in seccomp"
    );
    if docker_text(
        docker,
        &["image", "inspect", "--format", "{{.Id}}", IMAGE_REF],
    )
    .is_err()
    {
        run_docker(
            docker,
            &[
                "pull".into(),
                "--platform=linux/amd64".into(),
                IMAGE_REF.into(),
            ],
        )
        .context("pulling the pinned DeepSeek runtime image")?;
    }
    let image: serde_json::Value = serde_json::from_str(&docker_text(
        docker,
        &["image", "inspect", "--format", "{{json .}}", IMAGE_REF],
    )?)?;
    ensure!(
        image["Os"] == "linux"
            && image["Architecture"] == "amd64"
            && image["RepoDigests"].as_array().is_some_and(|digests| {
                digests
                    .iter()
                    .any(|digest| digest.as_str() == Some(IMAGE_REF))
            }),
        "DeepSeek Docker image platform or digest differs from its signed binding"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const RECIPE: &[u8] = include_bytes!(
        "../../../../catalog/drafts/deepseek-v4.1-flash-1017-iq2-xxs/managed-runtime-recipe-v1.json"
    );
    const MANIFEST: &[u8] = include_bytes!(
        "../../../../catalog/drafts/deepseek-v4.1-flash-1017-iq2-xxs/snapshot-manifest.json"
    );

    fn recipe(bytes: &[u8]) -> Recipe {
        let ManagedRuntimeRecipeV1::RtxDeepseekV41LlamaCppV1(recipe) =
            serde_json::from_slice(bytes).unwrap()
        else {
            panic!("expected a DeepSeek RTX recipe");
        };
        recipe
    }

    fn inputs<'a>(sidecars: &'a BTreeMap<String, PathBuf>) -> ManagedRuntimeInputs<'a> {
        let path = Path::new("/fixture");
        ManagedRuntimeInputs {
            home: path,
            docker: path,
            provider_id: "provider",
            enclave_id: "enclave",
            public_model_id: MODEL_ID,
            artifact_repo: REPO,
            artifact_revision: REVISION,
            snapshot_manifest_sidecar: SNAPSHOT_SIDECAR,
            snapshot_manifest_sha256: SNAPSHOT_SHA256,
            snapshot_file_count: SNAPSHOT_FILE_COUNT,
            snapshot_total_bytes: SNAPSHOT_BYTES,
            runtime_id: RUNTIME_ID,
            runtime_revision: BUILD_REVISION,
            container_image_digest: IMAGE_REF.split_once('@').unwrap().1,
            max_concurrent: 1,
            recipe_sha256: RECIPE_SHA256,
            recipe_path: path,
            snapshot_dir: path,
            sidecars,
        }
    }

    #[test]
    fn deepseek_1214_accepts_its_own_files_and_rejects_mixed_snapshots() {
        let binding: mayhem_engine::OpenAiCompatibleRuntimeBinding = serde_json::from_slice(include_bytes!(
            "../../../../catalog/drafts/deepseek-v4.1-flash-1214-iq2-xxs/runtime-binding.bootstrap.json"
        )).unwrap();
        binding.validate().unwrap();
        assert!(matches_catalog_binding(&binding));
        let id = mayhem_proto::DEEPSEEK_V41_1214_NATIVE_MODEL_ID;
        let profile = snapshot(id).unwrap();
        let data = include_bytes!(
            "../../../../catalog/drafts/deepseek-v4.1-flash-1214-iq2-xxs/managed-runtime-recipe-v1.json"
        );
        let manifest = include_bytes!(
            "../../../../catalog/drafts/deepseek-v4.1-flash-1214-iq2-xxs/snapshot-manifest.json"
        );
        assert_eq!(data.as_slice(), profile.recipe);
        assert_eq!(sha256_bytes(manifest), profile.manifest_sha256);
        let files: OpenAiCompatibleSnapshotManifest = serde_json::from_slice(manifest).unwrap();
        assert_eq!(files.files.len(), profile.files as usize);
        assert_eq!(files.files[0].path, profile.model);
        assert_eq!(files.files.last().unwrap().path, profile.projector);
        assert_eq!(files.files.iter().map(|f| f.size).sum::<u64>(), profile.bytes);
        let sidecars = BTreeMap::new();
        let next = ManagedRuntimeInputs {
            public_model_id: id,
            artifact_repo: profile.repo,
            artifact_revision: profile.revision,
            recipe_sha256: &binding.runtime_recipe_sha256,
            snapshot_manifest_sha256: profile.manifest_sha256,
            snapshot_file_count: profile.files,
            snapshot_total_bytes: profile.bytes,
            ..inputs(&sidecars)
        };
        let approved = recipe(data);
        approved.validate(&next).unwrap();
        assert!(recipe(RECIPE).validate(&next).is_err());
        assert!(approved.validate(&inputs(&sidecars)).is_err());
        assert!(approved.validate(&ManagedRuntimeInputs {
            artifact_revision: REVISION,
            ..next
        }).is_err());
        let mut mixed = binding.clone();
        mixed.served_model = MODEL_ID.to_owned();
        assert!(!matches_catalog_binding(&mixed));
        let mut mixed = binding.clone();
        mixed.snapshot_manifest_sha256 = SNAPSHOT_SHA256.to_owned();
        assert!(!matches_catalog_binding(&mixed));
        let mut mixed = binding;
        mixed.runtime_recipe_sha256 = RECIPE_SHA256.to_owned();
        assert!(!matches_catalog_binding(&mixed));
        assert!(snapshot("deepseek-ai/DeepSeek-V4.1-Flash-1214-alt").is_none());
    }

    #[test]
    fn catalog_binding_requires_the_native_vision_and_cache_profile() {
        let binding: mayhem_engine::OpenAiCompatibleRuntimeBinding = serde_json::from_slice(include_bytes!(
            "../../../../catalog/drafts/deepseek-v4.1-flash-1017-iq2-xxs/runtime-binding.bootstrap.json"
        )).unwrap();
        binding.validate().unwrap();
        assert!(matches_catalog_binding(&binding));
        let mut stale = binding;
        stale.capabilities.remove("prefix_cache");
        assert!(!matches_catalog_binding(&stale));
    }

    #[test]
    fn accepts_only_the_exact_signed_runtime_and_source() {
        assert_eq!(sha256_bytes(RECIPE), RECIPE_SHA256);
        let sidecars = BTreeMap::new();
        let inputs = inputs(&sidecars);
        let exact = recipe(RECIPE);
        exact.validate(&inputs).unwrap();
        for changed in [
            ManagedRuntimeInputs {
                public_model_id: "org/lookalike",
                ..inputs
            },
            ManagedRuntimeInputs {
                runtime_id: "other-runtime",
                ..inputs
            },
            ManagedRuntimeInputs {
                runtime_revision: "ade310008",
                ..inputs
            },
            ManagedRuntimeInputs {
                container_image_digest: "mutable",
                ..inputs
            },
            ManagedRuntimeInputs {
                artifact_revision: "main",
                ..inputs
            },
            ManagedRuntimeInputs {
                artifact_repo: "org/another-quant",
                ..inputs
            },
            ManagedRuntimeInputs {
                snapshot_manifest_sidecar: "other",
                ..inputs
            },
            ManagedRuntimeInputs {
                snapshot_manifest_sha256: "wrong",
                ..inputs
            },
            ManagedRuntimeInputs {
                snapshot_file_count: 6,
                ..inputs
            },
            ManagedRuntimeInputs {
                snapshot_total_bytes: 4096,
                ..inputs
            },
            ManagedRuntimeInputs {
                max_concurrent: 2,
                ..inputs
            },
            ManagedRuntimeInputs {
                recipe_sha256: "wrong",
                ..inputs
            },
        ] {
            assert!(exact.validate(&changed).is_err());
        }
        for (field, value) in [
            ("build_info", json!("b13146-ade310008")),
            ("model_file", json!("../other.gguf")),
            ("projector_file", json!("other.gguf")),
            ("server_library_sha256", json!("0000")),
            ("inference_library_sha256", json!("0000")),
            ("context", json!(1_048_576)),
            ("max_concurrent", json!(2)),
            ("fit_target_mib", json!(1024)),
            ("memory_bytes", json!(MEMORY_BYTES + 1)),
            ("memory_swap_bytes", json!(MEMORY_BYTES + 1)),
        ] {
            let mut changed: Value = serde_json::from_slice(RECIPE).unwrap();
            changed[field] = value;
            let changed = recipe(&serde_json::to_vec(&changed).unwrap());
            assert!(
                changed.validate(&inputs).is_err(),
                "accepted changed {field}"
            );
        }
        let mut unknown: Value = serde_json::from_slice(RECIPE).unwrap();
        unknown["extra_args"] = json!(["--host", "0.0.0.0"]);
        assert!(serde_json::from_value::<ManagedRuntimeRecipeV1>(unknown).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn qualified_slots_preserve_context_and_require_exact_recipe_digest() {
        let root = std::env::temp_dir();
        let sidecars = BTreeMap::new();
        for slots in [2, 3] {
            let mut raw: Value = serde_json::from_slice(RECIPE).unwrap();
            raw["max_concurrent"] = slots.into();
            let mut bytes = serde_json::to_vec_pretty(&raw).unwrap();
            bytes.push(b'\n');
            let digest = sha256_bytes(&bytes);
            let variant = recipe(&bytes);
            let mut signed = inputs(&sidecars);
            signed.max_concurrent = slots;
            assert!(variant.validate(&signed).is_err());
            signed.recipe_sha256 = &digest;
            variant.validate(&signed).unwrap();
            let args = variant.create_args(
                "test", &BTreeMap::new(), &root, &root.join("snapshot"),
                &root.join("server.so"), &root.join("inference.so"), 32123,
            ).unwrap();
            let value = |key| &args[args.iter().position(|v| v == key).unwrap() + 1];
            assert_eq!(value("--parallel"), &slots.to_string());
            assert_eq!(value("--ctx-size"), &(CONTEXT * slots).to_string());
            raw["fit_target_mib"] = 0.into();
            let changed_hash = sha256_bytes(&serde_json::to_vec_pretty(&raw).unwrap());
            signed.recipe_sha256 = &changed_hash;
            assert!(variant.validate(&signed).is_err());
        }
    }

    #[test]
    fn launch_is_confined_and_uses_the_signed_model_id_and_files() {
        let root = std::env::temp_dir();
        let snapshot = root.join("signed snapshot");
        let labels = BTreeMap::from([("mayhem.managed".into(), "true".into())]);
        let args = recipe(RECIPE)
            .create_args("mayhem-test", &labels, &root, &snapshot, &root.join("server.so"), &root.join("inference.so"), 32123)
            .unwrap();
        for required in [
            "--platform=linux/amd64",
            "--pull=never",
            "--restart=no",
            "--gpus=device=0",
            "--ipc=private",
            "--network=bridge",
            "--publish=127.0.0.1:32123:8080",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges:true",
            "--memory=120259084288",
            "--memory-swap=120259084288",
            "--label=mayhem.managed=true",
            "--entrypoint=/app/llama-server",
            "--offline",
            "--metrics",
            "--no-agent",
            IMAGE_REF,
        ] {
            assert!(args.iter().any(|arg| arg == required), "missing {required}");
        }
        assert!(args.contains(&owned_container_user_arg(&root).unwrap()));
        assert_eq!(
            args.iter()
                .filter(|arg| arg.starts_with("--publish"))
                .count(),
            1
        );
        assert_eq!(args.iter().filter(|arg| *arg == "--mount").count(), 3);
        let model_dir = format!("/model/{MODEL_ID}");
        let mount = format!(
            "type=bind,src={},dst={model_dir},readonly,bind-recursive=disabled",
            snapshot.display()
        );
        let model = format!("{model_dir}/{MODEL_FILE}");
        let projector = format!("{model_dir}/{PROJECTOR_FILE}");
        for expected in [
            ["--mount", &mount],
            ["--alias", MODEL_ID],
            ["--model", &model],
            ["--mmproj", &projector],
            ["--parallel", "1"],
            ["--ctx-size", "262144"],
            ["--fit", "on"],
            ["--fit-target", "4608"],
        ] {
            assert!(
                args.windows(2).any(|pair| pair == expected),
                "missing {expected:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn authenticated_manifest_covers_all_shards_and_rejects_bad_bind_sources() {
        let fixture =
            std::env::temp_dir().join(format!("mayhem-deepseek-{}", random_hex(8).unwrap()));
        let snapshot = fixture.join("snapshot");
        fs::create_dir_all(&snapshot).unwrap();
        let manifest_path = fixture.join("manifest.json");
        let sidecars = BTreeMap::from([(SNAPSHOT_SIDECAR.to_owned(), manifest_path.clone())]);
        let inputs = inputs(&sidecars);
        fs::write(&manifest_path, MANIFEST).unwrap();
        let mut manifest = read_snapshot_manifest(&inputs).unwrap();
        assert_eq!(manifest.files.len(), SNAPSHOT_FILE_COUNT as usize);
        assert_eq!(
            manifest.files.iter().map(|file| file.size).sum::<u64>(),
            SNAPSHOT_BYTES
        );
        assert_eq!(manifest.files[0].path, MODEL_FILE);
        assert!(manifest.files[5].path.ends_with("-00006-of-00006.gguf"));
        assert_eq!(manifest.files[6].path, PROJECTOR_FILE);
        // The layout check is independent of the model-sized content hashes.
        for file in &mut manifest.files {
            file.size = 1;
            fs::write(snapshot.join(&file.path), b"x").unwrap();
        }
        verify_snapshot_layout(&snapshot, &manifest).unwrap();
        fs::write(snapshot.join("extra.gguf"), b"x").unwrap();
        assert!(verify_snapshot_layout(&snapshot, &manifest).is_err());
        fs::remove_file(snapshot.join("extra.gguf")).unwrap();
        let projector = snapshot.join(PROJECTOR_FILE);
        fs::remove_file(&projector).unwrap();
        assert!(verify_snapshot_layout(&snapshot, &manifest).is_err());
        std::os::unix::fs::symlink(snapshot.join(MODEL_FILE), projector).unwrap();
        assert!(verify_snapshot_layout(&snapshot, &manifest).is_err());
        fs::write(&manifest_path, b"{}").unwrap();
        assert!(read_snapshot_manifest(&inputs).is_err());
        fs::remove_dir_all(fixture).unwrap();
    }
}
