use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use ed25519_dalek::{Signature, VerifyingKey};
use mayhem_attestation::AttestationPolicyChain;
use mayhem_gateway::MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS;
use mayhem_proto::{
    default_model_class, AdminAttestationPolicy, AdminEnclaveAttestationBinding,
    EndpointFamilyContract, EndpointSpecialitySelector, EndpointSpecialityTarget,
    EndpointValueType, ModelSpecialityDescriptor, MoneyAu, DEFAULT_MODEL_CLASS,
    ENDPOINT_OPENAI_CHAT_COMPLETIONS, USAGE_AUDIO_SECOND, USAGE_COMPUTE_SECOND, USAGE_FRAME,
    USAGE_IMAGE, USAGE_INPUT_CHARACTER, USAGE_INPUT_TOKEN, USAGE_MEGAPIXEL, USAGE_MEGAPIXEL_STEP,
    USAGE_OUTPUT_TOKEN, USAGE_PIXEL_FRAME, USAGE_STEP, USAGE_VIDEO_SECOND,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::managed_openai_compatible::{
    capacity, QWEN4_GB10_RUNTIME_ID, QWEN4_RECIPE,
};

const VERIFICATION_TOKEN_FINGERPRINT: &str = "token_fingerprint";
const VERIFICATION_SEED_PERCEPTUAL_HASH: &str = "seed_perceptual_hash";
const VERIFICATION_EMBEDDING_COSINE: &str = "embedding_cosine";
const VERIFICATION_TRANSCRIPT_MATCH: &str = "transcript_match";
const VERIFICATION_AUDIO_FINGERPRINT: &str = "audio_fingerprint";
const VERIFICATION_VIDEO_AV_FINGERPRINT: &str = "video_av_fingerprint";
const VERIFICATION_DECISION_FINGERPRINT: &str = "decision_fingerprint";
const VERIFICATION_ATTESTATION_OF_COMPUTE: &str = "attestation_of_compute";
const MODEL_CLASS_EMBEDDING: &str = "embedding";
const MODEL_CLASS_IMAGE_GENERATION: &str = "image-generation";
const MODEL_CLASS_VIDEO_GENERATION: &str = "video-generation";
const MODEL_CLASS_TTS: &str = "tts";
const MODEL_CLASS_STT: &str = "stt";
const MODEL_CLASS_AUDIO_GENERATION: &str = "audio-generation";
const MODEL_CLASS_MUSIC_GENERATION: &str = "music-generation";
const MODEL_CLASS_WORKFLOW: &str = "workflow";
const MODEL_CLASS_DECISION: &str = "decision";
const MAX_CATALOG_MODALITY_INFLIGHT_ITEMS: u32 = 1_024;
const MAX_CATALOG_MODALITY_ITEMS_PER_REQUEST: u32 = 1_024;
const MAX_VLLM_SPECULATIVE_TOKENS: u32 = 32;
const QWEN4_GB10_MODEL_ID: &str = "KitaniAI/Qwen4-35B-A3B-Uncensored";
const QWEN4_GB10_RUNTIME_REVISION: &str = "f247de72ba79b767ef778ec3b8ae042f77f56c13";
const QWEN4_GB10_RUNTIME_BUILD: &str = "0.1.dev26393+gf247de72b";
const QWEN4_GB10_IMAGE_DIGEST: &str =
    "sha256:d835af2c76ac370346ada7d8e8e61152fbf0a401b03f7732be3039fb49951d67";

#[derive(Debug, Clone)]
pub struct VerifyOptions {
    pub catalog_path: PathBuf,
    pub signature_path: PathBuf,
    pub keys_dir: PathBuf,
    pub canaries_dir: PathBuf,
    pub check_dev_downloads: bool,
    pub check_launch_sources: bool,
    pub hf_token_file: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct CatalogVerifyReport {
    pub ok: bool,
    pub catalog_path: PathBuf,
    pub signature_path: PathBuf,
    pub catalog_hash: String,
    pub key_id: String,
    pub model_count: usize,
    // Existing ledger readers count the top-level rows, regardless of optional extensions.
    #[serde(skip_serializing)]
    pub(crate) anchor_counts: (usize, usize),
    pub dev_model_count: usize,
    pub launch_model_count: usize,
    pub artifact_count: usize,
    pub canary_sets: Vec<String>,
    pub download_checks: Vec<DownloadCheckReport>,
    pub source_checks: Vec<SourceCheckReport>,
    pub errors: Vec<String>,
    pub attestation_policy_errors: Vec<String>,
    #[serde(skip_serializing)]
    attestation_authority: CatalogAttestationAuthority,
}

impl CatalogVerifyReport {
    pub(crate) fn verified_attestation_authority(&self) -> Option<&CatalogAttestationAuthority> {
        (self.ok && self.attestation_policy_errors.is_empty())
            .then_some(&self.attestation_authority)
    }
}

#[derive(Debug, Serialize)]
pub struct DownloadCheckReport {
    pub model_id: String,
    pub artifact: String,
    pub repo: String,
    pub revision: String,
    pub path: String,
    pub ok: bool,
}

#[derive(Debug, Serialize)]
pub struct SourceCheckReport {
    pub model_id: String,
    pub artifact: String,
    pub repo: String,
    pub revision: String,
    pub path: String,
    pub url: String,
    pub artifact_root_kind: String,
    pub source_sha256: Option<String>,
    pub status: Option<u16>,
    pub ok: bool,
    pub error: Option<String>,
    pub metadata_errors: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CatalogDocument {
    pub(crate) schema_version: u32,
    pub(crate) catalog_id: String,
    pub(crate) generated_at: String,
    #[serde(default)]
    pub(crate) generation_execution_profiles: BTreeMap<String, CatalogGenerationExecutionProfile>,
    #[serde(default)]
    pub(crate) vllm_execution_profiles: BTreeMap<String, CatalogVllmExecutionProfile>,
    #[serde(default)]
    pub(crate) vllm_execution_modes: BTreeMap<String, BTreeMap<String, CatalogExecutionMode>>,
    #[serde(default)]
    pub(crate) managed_execution_modes: BTreeMap<String, BTreeMap<String, CatalogExecutionMode>>,
    pub(crate) models: Vec<CatalogModel>,
    #[serde(skip)]
    pub(crate) deferred_model_versions: BTreeMap<String, String>,
}

impl CatalogDocument {
    pub(crate) fn execution_mode_maps(
        &self,
    ) -> impl Iterator<
        Item = (
            &str,
            &str,
            &BTreeMap<String, BTreeMap<String, CatalogExecutionMode>>,
        ),
    > {
        [
            ("vllm_execution_modes", "vllm", &self.vllm_execution_modes),
            (
                "managed_execution_modes",
                "openai-compatible",
                &self.managed_execution_modes,
            ),
        ]
        .into_iter()
    }

    pub(crate) fn all_execution_modes(&self) -> impl Iterator<Item = &CatalogExecutionMode> {
        self.execution_mode_maps()
            .flat_map(|(_, _, roots)| roots.values())
            .flat_map(|modes| modes.values())
    }

    pub(crate) fn generation_execution_profile(
        &self,
        artifact_root: &str,
    ) -> Option<&CatalogGenerationExecutionProfile> {
        self.generation_execution_profiles.get(artifact_root)
    }

    pub(crate) fn vllm_execution_profile(
        &self,
        artifact_root: &str,
    ) -> Option<&CatalogVllmExecutionProfile> {
        self.vllm_execution_profiles.get(artifact_root)
    }

    pub(crate) fn execution_mode(
        &self,
        artifact_root: &str,
        mode_id: &str,
    ) -> Option<&CatalogExecutionMode> {
        self.vllm_execution_modes
            .get(artifact_root)
            .and_then(|modes| modes.get(mode_id))
            .or_else(|| {
                self.managed_execution_modes
                    .get(artifact_root)?
                    .get(mode_id)
            })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogGenerationExecutionProfile {
    pub(crate) schema_version: u32,
    pub(crate) engine: String,
    pub(crate) independent_dispatch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_concurrent: Option<u32>,
    pub(crate) request_modalities: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) topology: Option<mayhem_proto::GenerationExecutionTopology>,
    pub(crate) proof_sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogVllmExecutionProfile {
    pub(crate) schema_version: u32,
    pub(crate) engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) runtime: Option<crate::python_runtime::VllmRuntime>,
    pub(crate) enforce_eager: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) compilation_mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cudagraph_mode: Option<String>,
    pub(crate) linear_backend: String,
    pub(crate) moe_backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) speculative_decoding: Option<CatalogVllmSpeculativeDecodingProfile>,
    pub(crate) proof_sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogVllmSpeculativeDecodingProfile {
    pub(crate) method: String,
    pub(crate) num_speculative_tokens: u32,
}

/// The legacy vLLM JSON remains byte-for-byte unchanged. Managed alternatives
/// carry a distinct typed profile and a distinct authenticated policy domain.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum CatalogExecutionProfile {
    Vllm(CatalogVllmExecutionProfile),
    Managed(CatalogManagedExecutionProfile),
}

impl CatalogExecutionProfile {
    pub(crate) fn vllm(&self) -> Option<&CatalogVllmExecutionProfile> {
        match self {
            Self::Vllm(profile) => Some(profile),
            Self::Managed(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn vllm_mut(&mut self) -> Option<&mut CatalogVllmExecutionProfile> {
        match self {
            Self::Vllm(profile) => Some(profile),
            Self::Managed(_) => None,
        }
    }

    pub(crate) fn managed(&self) -> Option<&CatalogManagedExecutionProfile> {
        match self {
            Self::Managed(profile) => Some(profile),
            Self::Vllm(_) => None,
        }
    }

    pub(crate) fn engine(&self) -> &str {
        match self {
            Self::Vllm(profile) => &profile.engine,
            Self::Managed(profile) => &profile.engine,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogManagedExecutionProfile {
    pub(crate) schema_version: u32,
    pub(crate) engine: String,
    pub(crate) architecture: String,
    pub(crate) runtime: mayhem_engine::OpenAiCompatibleRuntimeBinding,
    /// Additional runtime dependencies; overriding a baseline sidecar is forbidden.
    pub(crate) sidecars: BTreeMap<String, CatalogArtifactSidecar>,
    pub(crate) proof_sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogExecutionMode {
    pub(crate) schema_version: u32,
    pub(crate) profile: CatalogExecutionProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) generation_execution_profile: Option<CatalogGenerationExecutionProfile>,
    pub(crate) requests: mayhem_proto::ExecutionModeRequestPolicy,
    pub(crate) canary: CanaryRef,
    pub(crate) canary_set_sha256: String,
    pub(crate) modality_fingerprints: BTreeMap<String, String>,
    pub(crate) resource_profiles: BTreeMap<String, CatalogModalityResourceProfile>,
    pub(crate) speciality_calibrations:
        BTreeMap<String, BTreeMap<String, CatalogSpecialityCalibration>>,
}

impl CatalogExecutionMode {
    pub(crate) fn binding(
        &self,
        artifact_root: &str,
        mode_id: &str,
    ) -> Result<mayhem_proto::ExecutionModeBinding> {
        let serialized_mode = serde_json::to_value(self)?;
        match &self.profile {
            CatalogExecutionProfile::Vllm(_) => {
                mayhem_proto::vllm_execution_mode_binding(artifact_root, mode_id, &serialized_mode)
            }
            CatalogExecutionProfile::Managed(_) => mayhem_proto::managed_execution_mode_binding(
                artifact_root,
                mode_id,
                &serialized_mode,
            ),
        }
        .map_err(anyhow::Error::msg)
    }
}

pub(crate) fn execution_mode_model(
    model: &CatalogModel,
    artifact_name: &str,
    mode: &CatalogExecutionMode,
) -> Result<CatalogModel> {
    let artifact = model
        .artifacts
        .get(artifact_name)
        .with_context(|| format!("unknown execution mode artifact {artifact_name}"))?;
    if artifact.engine != mode.profile.engine() || mode.schema_version != 1 {
        bail!("execution mode must match its baseline artifact engine and schema version 1");
    }
    let mut errors = Vec::new();
    validate_execution_profile(
        "execution mode",
        model,
        artifact_name,
        artifact,
        &mode.profile,
        &mut errors,
    );
    validate_mode_generation_execution_profile(
        "execution mode",
        model,
        artifact,
        mode,
        &mut errors,
    );
    validate_execution_mode_request_policy("execution mode", model, mode, &mut errors);
    if mode
        .profile
        .vllm()
        .is_some_and(|profile| profile.speculative_decoding.is_some())
        && model.sampling.min_p.is_some_and(|value| value != 0.0)
    {
        errors.push("execution mode cannot inherit a nonzero min_p sampling default".to_owned());
    }
    if !safe_execution_mode_canary_id(&mode.canary.set_id)
        || mode.canary.set_id == model.canary.set_id
        || !is_lower_hex_len(&mode.canary_set_sha256, 64)
    {
        errors.push("execution mode requires its own canary set and exact input hash".to_owned());
    }
    if mode.canary.verification_method != model.canary.verification_method
        || mode.canary.match_min != model.canary.match_min
        || mode.canary.verification_tolerance_bps != model.canary.verification_tolerance_bps
    {
        errors.push("execution mode must preserve baseline verification rules".to_owned());
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }

    let mut effective = model.clone();
    effective.artifacts.retain(|name, _| name == artifact_name);
    if let Some(profile) = mode.profile.managed() {
        let artifact = effective
            .artifacts
            .get_mut(artifact_name)
            .expect("retained artifact");
        artifact.openai_compatible = Some(profile.runtime.clone());
        artifact.sidecars.extend(profile.sidecars.clone());
    }
    effective.adapter.endpoint_families.retain(|contract| {
        mode.requests
            .endpoint_families
            .iter()
            .any(|policy| policy.family == contract.family)
    });
    for contract in &mut effective.adapter.endpoint_families {
        let restrictions = mode
            .requests
            .endpoint_families
            .iter()
            .find(|policy| policy.family == contract.family)
            .expect("retained mode family");
        for (path, restriction) in &restrictions.request_attribute_specs {
            let mut spec = restriction.clone();
            let original = &contract.request_attribute_specs[path];
            if let Some(default) = &original.default {
                mayhem_proto::validate_endpoint_attribute_value(&spec, default)
                    .map_err(anyhow::Error::msg)
                    .with_context(|| {
                        format!("execution mode cannot serve inherited default for {path}")
                    })?;
                spec.default = Some(default.clone());
            }
            contract.request_attribute_specs.insert(path.clone(), spec);
        }
    }
    effective.canary = mode.canary.clone();
    effective.modality_assessment.calibrated_fingerprints =
        BTreeMap::from([(artifact_name.to_owned(), mode.modality_fingerprints.clone())]);
    effective.modality_assessment.resource_profiles =
        BTreeMap::from([(artifact_name.to_owned(), mode.resource_profiles.clone())]);
    effective.speciality_assessment.calibrated = BTreeMap::from([(
        artifact_name.to_owned(),
        mode.speciality_calibrations.clone(),
    )]);
    Ok(effective)
}

/// The optional attestation authority carried inside the signed catalog bytes.
///
/// This is decoded separately from `CatalogDocument` so existing catalog
/// construction tools cannot accidentally synthesize or preserve authority
/// fields without an explicit signed-catalog workflow.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct CatalogAttestationAuthority {
    #[serde(default)]
    pub(crate) attestation_policy_chain: Option<Vec<AdminAttestationPolicy>>,
    #[serde(default)]
    pub(crate) enclave_attestation_bindings: Vec<AdminEnclaveAttestationBinding>,
}

impl CatalogAttestationAuthority {
    #[cfg(test)]
    pub(crate) fn is_tier1_only(&self) -> bool {
        self.attestation_policy_chain.is_none()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogModel {
    pub(crate) model_id: String,
    #[serde(default = "default_model_class")]
    pub(crate) model_class: String,
    pub(crate) family: String,
    pub(crate) params_b: f64,
    pub(crate) tier: String,
    #[serde(default)]
    pub(crate) min_app_version: Option<String>,
    pub(crate) provenance: Provenance,
    pub(crate) artifacts: BTreeMap<String, CatalogArtifact>,
    pub(crate) caps: CatalogCaps,
    pub(crate) requirements: CatalogRequirements,
    pub(crate) adapter: CatalogAdapter,
    pub(crate) modality_assessment: CatalogModalityAssessment,
    #[serde(default)]
    pub(crate) speciality_assessment: CatalogSpecialityAssessment,
    #[serde(default)]
    pub(crate) sampling: CatalogSamplingProfile,
    #[serde(default)]
    pub(crate) workflow: Option<mayhem_proto::ComfyWorkflowCatalogPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workflow_media: Option<mayhem_proto::ComfyWorkflowMedia>,
    pub(crate) canary: CanaryRef,
    pub(crate) price_ref_au: PriceRef,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
pub(crate) struct CatalogSamplingProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) top_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) top_k: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) min_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) repeat_penalty: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) frequency_penalty: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) presence_penalty: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) reasoning_effort_overrides: BTreeMap<String, CatalogSamplingProfile>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) repeat_penalty_adjustable: bool,
}

impl CatalogSamplingProfile {
    pub(crate) fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.top_p.is_none()
            && self.top_k.is_none()
            && self.min_p.is_none()
            && self.repeat_penalty.is_none()
            && self.frequency_penalty.is_none()
            && self.presence_penalty.is_none()
            && self.reasoning_effort_overrides.is_empty()
            && !self.repeat_penalty_adjustable
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct CatalogModalityAssessment {
    pub(crate) detected: Vec<String>,
    pub(crate) evidence: Vec<String>,
    #[serde(default)]
    pub(crate) calibrated_fingerprints: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) resource_profiles:
        BTreeMap<String, BTreeMap<String, CatalogModalityResourceProfile>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct CatalogModalityResourceProfile {
    pub(crate) unit: String,
    pub(crate) measurement_source: String,
    pub(crate) max_item_bytes: u64,
    pub(crate) max_item_units: u64,
    pub(crate) measured_item_bytes: u64,
    pub(crate) measured_item_units: u64,
    pub(crate) measured_working_set_bytes: u64,
    pub(crate) calibration_baseline_memory_bytes: u64,
    pub(crate) calibration_peak_memory_bytes: u64,
    pub(crate) calibration_f13_budget_bytes: u64,
    pub(crate) default_max_inflight_items: u32,
    pub(crate) default_max_items_per_request: u32,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct CatalogSpecialityAssessment {
    #[serde(default)]
    pub(crate) detected: Vec<String>,
    #[serde(default)]
    pub(crate) evidence: Vec<String>,
    #[serde(default)]
    pub(crate) unsupported: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) calibrated:
        BTreeMap<String, BTreeMap<String, BTreeMap<String, CatalogSpecialityCalibration>>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct CatalogSpecialityCalibration {
    pub(crate) fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verification_method: Option<String>,
    pub(crate) token_prefixes: BTreeMap<String, Vec<i32>>,
    pub(crate) output_tokens_min: u64,
    pub(crate) output_tokens_max: u64,
    pub(crate) reasoning_tokens_min: u64,
    pub(crate) reasoning_tokens_max: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Provenance {
    pub(crate) source: SourceRef,
    #[serde(default)]
    pub(crate) conversion: Vec<ConversionRef>,
    pub(crate) license: String,
    pub(crate) license_sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct SourceRef {
    pub(crate) kind: String,
    pub(crate) repo: String,
    pub(crate) revision: String,
    #[serde(default)]
    pub(crate) publisher_key: Option<String>,
}

pub(crate) fn huggingface_resolve_url(source: &SourceRef, path: &str) -> Result<String> {
    validate_huggingface_source("artifact", "source", source)
        .map_err(|errors| anyhow::anyhow!("{}", errors.join("; ")))?;
    validate_huggingface_path("artifact", "path", path)
        .map_err(|errors| anyhow::anyhow!("{}", errors.join("; ")))?;
    Ok(format!(
        "https://huggingface.co/{}/resolve/{}/{}",
        source.repo, source.revision, path
    ))
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ConversionRef {
    pub(crate) tool: String,
    pub(crate) method: String,
    pub(crate) input_sha256: String,
    pub(crate) output_sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogArtifact {
    pub(crate) engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) openai_compatible: Option<mayhem_engine::OpenAiCompatibleRuntimeBinding>,
    #[serde(default)]
    pub(crate) stable_diffusion_cpp: Option<mayhem_engine::StableDiffusionCppConfig>,
    #[serde(default)]
    pub(crate) mlx_runtime: mayhem_engine::MlxRuntimeConfig,
    #[serde(default)]
    pub(crate) kv_cache: Option<CatalogKvCacheProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) speciality_levels: Option<BTreeMap<String, Vec<String>>>,
    pub(crate) source: SourceRef,
    #[serde(default)]
    pub(crate) upstream_source: Option<SourceRef>,
    pub(crate) path: String,
    pub(crate) artifact_root: String,
    pub(crate) artifact_root_kind: String,
    pub(crate) weights_bytes: u64,
    #[serde(default)]
    pub(crate) source_sha256: Option<String>,
    #[serde(default)]
    pub(crate) tokenizer_sha256: Option<String>,
    #[serde(default)]
    pub(crate) chat_template_sha256: Option<String>,
    #[serde(default)]
    pub(crate) min_compute_cap: Option<String>,
    #[serde(default)]
    pub(crate) download_check: bool,
    #[serde(default)]
    pub(crate) notes: Option<String>,
    #[serde(default)]
    pub(crate) sidecars: BTreeMap<String, CatalogArtifactSidecar>,
}

pub(crate) fn artifact_effective_speciality_levels(
    model: &CatalogModel,
    artifact: &CatalogArtifact,
) -> BTreeMap<String, Vec<String>> {
    artifact.speciality_levels.clone().unwrap_or_else(|| {
        model
            .adapter
            .specialities
            .iter()
            .map(|descriptor| {
                (
                    descriptor.name.clone(),
                    descriptor
                        .levels
                        .iter()
                        .map(|level| level.name.clone())
                        .collect(),
                )
            })
            .collect()
    })
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct CatalogKvCacheProfile {
    pub(crate) dtype: String,
    pub(crate) bits: u8,
    pub(crate) group_size: u32,
    pub(crate) quantized_start_tokens: u32,
    pub(crate) full_attention_layers: u32,
    pub(crate) total_layers: u32,
    pub(crate) bytes_per_token: u64,
    pub(crate) measurement_source: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct CatalogArtifactSidecar {
    pub(crate) source: SourceRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) upstream_source: Option<SourceRef>,
    pub(crate) path: String,
    pub(crate) artifact_root: String,
    pub(crate) artifact_root_kind: String,
    pub(crate) weights_bytes: u64,
    pub(crate) source_sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CatalogCaps {
    pub(crate) tools: bool,
    pub(crate) json: bool,
    pub(crate) ctx_max: u64,
    pub(crate) vision: bool,
    #[serde(default)]
    pub(crate) image: bool,
    #[serde(default)]
    pub(crate) video: bool,
    #[serde(default)]
    pub(crate) audio: bool,
    #[serde(default)]
    pub(crate) output_modality: Option<String>,
    #[serde(default)]
    pub(crate) output_modalities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CatalogRequirements {
    pub(crate) min_ram_gb: u64,
    pub(crate) min_vram_gb_full_offload: u64,
    #[serde(default)]
    pub(crate) cpu_flags: Vec<String>,
    #[serde(default)]
    pub(crate) backends: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogAdapter {
    pub(crate) endpoint_families: Vec<EndpointFamilyContract>,
    #[serde(default = "default_chat_template_id")]
    pub(crate) chat_template_id: String,
    #[serde(default = "default_tool_call_strategy")]
    pub(crate) tool_call_strategy: String,
    #[serde(default = "default_reasoning_passthrough")]
    pub(crate) reasoning_passthrough: String,
    pub(crate) modality_set: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) specialities: Vec<ModelSpecialityDescriptor>,
}

impl Default for CatalogAdapter {
    fn default() -> Self {
        Self {
            endpoint_families: vec![default_chat_endpoint_contract()],
            chat_template_id: default_chat_template_id(),
            tool_call_strategy: default_tool_call_strategy(),
            reasoning_passthrough: default_reasoning_passthrough(),
            modality_set: default_modality_set(),
            specialities: Vec::new(),
        }
    }
}

fn default_chat_endpoint_contract() -> EndpointFamilyContract {
    endpoint_contract_template(ENDPOINT_OPENAI_CHAT_COMPLETIONS)
        .expect("the built-in chat endpoint contract exists")
}

pub(crate) fn endpoint_contract_template(family: &str) -> Option<EndpointFamilyContract> {
    mayhem_proto::endpoint_family_contract_template(family)
}
fn default_chat_template_id() -> String {
    "generic_chatml".to_owned()
}

fn default_tool_call_strategy() -> String {
    "mayhem_json".to_owned()
}

fn default_reasoning_passthrough() -> String {
    "strip".to_owned()
}

fn default_modality_set() -> Vec<String> {
    vec!["text".to_owned()]
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct CanaryRef {
    pub(crate) set_id: String,
    pub(crate) match_min: f64,
    #[serde(default = "default_canary_verification_method")]
    pub(crate) verification_method: String,
    #[serde(default)]
    pub(crate) verification_tolerance_bps: Option<u32>,
    #[serde(default)]
    pub(crate) fingerprints: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) token_prefixes: BTreeMap<String, BTreeMap<String, Vec<i32>>>,
    #[serde(default)]
    pub(crate) perceptual_hashes: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) embedding_vectors: BTreeMap<String, BTreeMap<String, Vec<f32>>>,
    #[serde(default)]
    pub(crate) transcripts: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) audio_fingerprints: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) video_fingerprints: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) decision_fingerprints: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PriceRef {
    pub(crate) denom: String,
    #[serde(default, with = "mayhem_proto::decimal_u128")]
    pub(crate) in_per_1k: MoneyAu,
    #[serde(default, with = "mayhem_proto::decimal_u128")]
    pub(crate) out_per_1k: MoneyAu,
    #[serde(default)]
    pub(crate) rate_map: Vec<CatalogRateMapEntry>,
    #[serde(default, with = "mayhem_proto::decimal_u128")]
    pub(crate) per_req_au: MoneyAu,
    #[serde(default, with = "mayhem_proto::decimal_u128")]
    pub(crate) min_session_au: MoneyAu,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CatalogRateMapEntry {
    pub(crate) unit: String,
    #[serde(with = "mayhem_proto::decimal_u128")]
    pub(crate) per_unit_au: MoneyAu,
    pub(crate) granularity: u64,
}

#[derive(Debug, Deserialize)]
struct CatalogSignature {
    schema_version: u32,
    alg: String,
    signed_path: String,
    key_id: String,
    public_key: String,
    blake3: String,
    sig: String,
}

#[derive(Debug, Deserialize)]
struct CatalogKey {
    key_id: String,
    alg: String,
    public_key: String,
    status: String,
    created_at: String,
}

#[derive(Debug, Deserialize)]
struct CanarySet {
    set_id: String,
    #[serde(default)]
    prompts: Vec<CanarySetPrompt>,
}

#[derive(Debug, Deserialize)]
struct CanarySetPrompt {
    id: String,
    #[serde(default)]
    messages: Vec<Value>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    audio_b64: Option<String>,
    #[serde(default)]
    temperature: Option<f64>,
    #[serde(default)]
    decision_temperature: Option<Value>,
    #[serde(default)]
    top_p: Option<f64>,
    #[serde(default)]
    top_k: Option<i32>,
    #[serde(default)]
    min_p: Option<f64>,
    #[serde(default)]
    repeat_penalty: Option<f64>,
    #[serde(default)]
    frequency_penalty: Option<f64>,
    #[serde(default)]
    presence_penalty: Option<f64>,
    #[serde(default)]
    seed: Option<u64>,
    #[serde(default)]
    max_tokens: Option<u32>,
    #[serde(flatten)]
    endpoint_attributes: BTreeMap<String, Value>,
}

fn default_canary_verification_method() -> String {
    VERIFICATION_TOKEN_FINGERPRINT.to_owned()
}

pub fn verify(options: VerifyOptions) -> Result<CatalogVerifyReport> {
    let version = semver::Version::parse(env!("CARGO_PKG_VERSION"))?;
    verify_with_version(options, Some(&version))
}

pub(crate) fn verify_for_publication(options: VerifyOptions) -> Result<CatalogVerifyReport> {
    verify_with_version(options, None)
}

fn verify_with_version(
    options: VerifyOptions,
    version: Option<&semver::Version>,
) -> Result<CatalogVerifyReport> {
    let mut errors = Vec::new();
    let catalog_bytes = fs::read(&options.catalog_path)
        .with_context(|| format!("reading {}", options.catalog_path.display()))?;
    let catalog_hash = blake3::hash(&catalog_bytes).to_hex().to_string();
    let signature_text = fs::read_to_string(&options.signature_path)
        .with_context(|| format!("reading {}", options.signature_path.display()))?;
    let signature: CatalogSignature = serde_json::from_str(&signature_text)
        .with_context(|| format!("parsing {}", options.signature_path.display()))?;

    validate_signature_metadata(&signature, &catalog_hash, &options, &mut errors);
    if errors.is_empty() {
        if let Err(err) = verify_signature_bytes(&catalog_bytes, &signature) {
            errors.push(err.to_string());
        }
    }

    let (catalog, anchor_counts) = match decode_document_with_anchor_counts(&catalog_bytes, version)
        .with_context(|| format!("parsing {}", options.catalog_path.display()))
    {
        Ok(catalog) => catalog,
        Err(err) => {
            errors.push(err.to_string());
            return Ok(failed_report(options, signature, catalog_hash, errors));
        }
    };
    let (attestation_authority, attestation_policy_errors) =
        validated_catalog_attestation_authority(&catalog_bytes);

    let mut model_ids = BTreeSet::new();
    let canary_sets = catalog_canary_sets(&catalog);
    let mut artifact_count = 0usize;
    let mut dev_model_count = 0usize;
    let mut launch_model_count = 0usize;
    validate_catalog(&catalog, &mut errors);

    for model in &catalog.models {
        if !model_ids.insert(model.model_id.clone()) {
            errors.push(format!("duplicate model_id {}", model.model_id));
        }
        match model.tier.as_str() {
            "dev" => dev_model_count += 1,
            "launch" => launch_model_count += 1,
            other => errors.push(format!("{} has invalid tier {}", model.model_id, other)),
        }
        artifact_count += model.artifacts.len();
        validate_model(model, &mut errors);
    }
    if launch_model_count < 1 {
        errors.push("catalog must contain at least one launch entry".to_owned());
    }

    for set_id in &canary_sets {
        validate_canary_set(&options.canaries_dir, set_id, &mut errors);
    }
    for model in &catalog.models {
        validate_model_canary_modality_coverage(&options.canaries_dir, model, &mut errors);
    }
    validate_execution_mode_canary_files(&catalog, &options.canaries_dir, &mut errors);

    let download_checks = if options.check_dev_downloads && errors.is_empty() {
        run_download_checks(&catalog, options.hf_token_file.as_deref())?
    } else {
        Vec::new()
    };
    let source_checks = if options.check_launch_sources && errors.is_empty() {
        run_source_checks(&catalog, options.hf_token_file.as_deref(), true)?
    } else {
        Vec::new()
    };

    Ok(CatalogVerifyReport {
        ok: errors.is_empty()
            && attestation_policy_errors.is_empty()
            && download_checks.iter().all(|check| check.ok)
            && source_checks.iter().all(|check| check.ok),
        catalog_path: options.catalog_path,
        signature_path: options.signature_path,
        catalog_hash,
        key_id: signature.key_id,
        model_count: catalog.models.len(),
        anchor_counts,
        dev_model_count,
        launch_model_count,
        artifact_count,
        canary_sets: canary_sets.into_iter().collect(),
        download_checks,
        source_checks,
        errors,
        attestation_policy_errors,
        attestation_authority,
    })
}

fn catalog_canary_sets(catalog: &CatalogDocument) -> BTreeSet<String> {
    catalog
        .models
        .iter()
        .map(|model| model.canary.set_id.clone())
        .chain(
            catalog
                .all_execution_modes()
                .map(|mode| mode.canary.set_id.clone()),
        )
        .collect()
}

pub(crate) fn verify_signed_catalog_base(
    catalog_path: &Path,
    signature_path: &Path,
    keys_dir: &Path,
) -> Result<String> {
    let catalog_bytes =
        fs::read(catalog_path).with_context(|| format!("reading {}", catalog_path.display()))?;
    let catalog_hash = blake3::hash(&catalog_bytes).to_hex().to_string();
    let signature_text = fs::read_to_string(signature_path)
        .with_context(|| format!("reading {}", signature_path.display()))?;
    let signature: CatalogSignature = serde_json::from_str(&signature_text)
        .with_context(|| format!("parsing {}", signature_path.display()))?;
    let options = VerifyOptions {
        catalog_path: catalog_path.to_path_buf(),
        signature_path: signature_path.to_path_buf(),
        keys_dir: keys_dir.to_path_buf(),
        canaries_dir: PathBuf::new(),
        check_dev_downloads: false,
        check_launch_sources: false,
        hf_token_file: None,
    };
    let mut errors = Vec::new();
    validate_signature_metadata(&signature, &catalog_hash, &options, &mut errors);
    if errors.is_empty() {
        if let Err(err) = verify_signature_bytes(&catalog_bytes, &signature) {
            errors.push(err.to_string());
        }
    }

    let catalog = decode_document(&catalog_bytes, None)
        .with_context(|| format!("parsing signed base catalog {}", catalog_path.display()))?;
    let mut model_ids = BTreeSet::new();
    validate_catalog(&catalog, &mut errors);
    for model in &catalog.models {
        if !model_ids.insert(model.model_id.clone()) {
            errors.push(format!("duplicate model_id {}", model.model_id));
        }
        validate_model(model, &mut errors);
    }
    if catalog.models.is_empty() {
        errors.push("signed base catalog must contain at least one model".to_owned());
    }
    if !errors.is_empty() {
        bail!(
            "signed base catalog verification failed: {}",
            errors.join("; ")
        );
    }
    Ok(catalog_hash)
}

pub(crate) fn load_document(path: &Path) -> Result<CatalogDocument> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let version = semver::Version::parse(env!("CARGO_PKG_VERSION"))?;
    decode_document(&bytes, Some(&version)).with_context(|| format!("parsing {}", path.display()))
}

fn decode_document(bytes: &[u8], version: Option<&semver::Version>) -> Result<CatalogDocument> {
    Ok(decode_document_with_anchor_counts(bytes, version)?.0)
}

fn decode_document_with_anchor_counts(
    bytes: &[u8],
    version: Option<&semver::Version>,
) -> Result<(CatalogDocument, (usize, usize))> {
    let legacy: CatalogDocument = serde_json::from_slice(bytes)?;
    let counts = (
        legacy.models.len(),
        legacy.models.iter().map(|model| model.artifacts.len()).sum(),
    );
    let raw: Value = serde_json::from_slice(bytes)?;
    if raw.get("model_extensions").is_none() {
        return Ok((legacy, counts));
    }
    let deferred_model_versions = version
        .map(|version| mayhem_proto::deferred_catalog_models(&raw, version))
        .transpose().map_err(anyhow::Error::msg)?.unwrap_or_default();
    let visible = mayhem_proto::project_catalog_models(raw, version).map_err(anyhow::Error::msg)?;
    let mut document: CatalogDocument = serde_json::from_value(visible)?;
    document.deferred_model_versions = deferred_model_versions;
    Ok((document, counts))
}

pub(crate) fn document_for_authoring(raw: Value) -> Result<CatalogDocument> {
    let all_models = mayhem_proto::project_catalog_models(raw, None).map_err(anyhow::Error::msg)?;
    Ok(serde_json::from_value(all_models)?)
}

fn failed_report(
    options: VerifyOptions,
    signature: CatalogSignature,
    catalog_hash: String,
    errors: Vec<String>,
) -> CatalogVerifyReport {
    CatalogVerifyReport {
        ok: false,
        catalog_path: options.catalog_path,
        signature_path: options.signature_path,
        catalog_hash,
        key_id: signature.key_id,
        model_count: 0,
        anchor_counts: (0, 0),
        dev_model_count: 0,
        launch_model_count: 0,
        artifact_count: 0,
        canary_sets: Vec::new(),
        download_checks: Vec::new(),
        source_checks: Vec::new(),
        errors,
        attestation_policy_errors: Vec::new(),
        attestation_authority: CatalogAttestationAuthority::default(),
    }
}

fn validate_signature_metadata(
    signature: &CatalogSignature,
    catalog_hash: &str,
    options: &VerifyOptions,
    errors: &mut Vec<String>,
) {
    if signature.schema_version != 1 {
        errors.push("signature schema_version must be 1".to_owned());
    }
    if signature.alg != "ed25519" {
        errors.push("signature alg must be ed25519".to_owned());
    }
    if signature.blake3 != catalog_hash {
        errors.push(format!(
            "catalog hash mismatch: signature has {}, file is {}",
            signature.blake3, catalog_hash
        ));
    }
    if !is_hex_len(&signature.public_key, 64) {
        errors.push("signature public_key must be 32-byte hex".to_owned());
    }
    if !is_hex_len(&signature.sig, 128) {
        errors.push("signature sig must be 64-byte hex".to_owned());
    }
    if let Some(file_name) = options
        .catalog_path
        .file_name()
        .and_then(|value| value.to_str())
    {
        if signature.signed_path != format!("catalog/{file_name}") {
            errors.push(format!(
                "signature signed_path {} does not match catalog/{file_name}",
                signature.signed_path
            ));
        }
    }

    let key_path = options.keys_dir.join(format!("{}.json", signature.key_id));
    match fs::read_to_string(&key_path)
        .with_context(|| format!("reading catalog key {}", key_path.display()))
        .and_then(|text| {
            serde_json::from_str::<CatalogKey>(&text)
                .with_context(|| format!("parsing catalog key {}", key_path.display()))
        }) {
        Ok(key) => {
            if key.key_id != signature.key_id {
                errors.push(format!(
                    "key file id {} does not match signature",
                    key.key_id
                ));
            }
            if key.alg != signature.alg {
                errors.push(format!("key alg {} does not match signature", key.alg));
            }
            if key.public_key != signature.public_key {
                errors.push("key public_key does not match signature".to_owned());
            }
            if key.status != "active" {
                errors.push(format!("catalog key {} is not active", key.key_id));
            }
            if key.created_at.trim().is_empty() {
                errors.push(format!("catalog key {} has empty created_at", key.key_id));
            }
        }
        Err(err) => errors.push(err.to_string()),
    }
}

fn verify_signature_bytes(catalog_bytes: &[u8], signature: &CatalogSignature) -> Result<()> {
    let public_key_bytes = hex_to_array::<32>(&signature.public_key)?;
    let sig_bytes = hex_to_vec(&signature.sig)?;
    let key = VerifyingKey::from_bytes(&public_key_bytes).context("invalid catalog public key")?;
    let sig = Signature::from_slice(&sig_bytes).context("invalid catalog signature bytes")?;
    key.verify_strict(catalog_bytes, &sig)
        .context("catalog signature verification failed")
}

fn validate_catalog(catalog: &CatalogDocument, errors: &mut Vec<String>) {
    if catalog.schema_version != 1 {
        errors.push("catalog schema_version must be 1".to_owned());
    }
    if catalog.catalog_id.trim().is_empty() {
        errors.push("catalog_id is required".to_owned());
    }
    if catalog.generated_at.trim().is_empty() {
        errors.push("generated_at is required".to_owned());
    }
    validate_generation_execution_profiles(catalog, errors);
    validate_vllm_execution_profiles(catalog, errors);
    validate_vllm_execution_modes(catalog, errors);
}

fn validate_generation_execution_profiles(catalog: &CatalogDocument, errors: &mut Vec<String>) {
    let mut primary_artifacts = BTreeMap::<&str, Vec<(&CatalogModel, &CatalogArtifact)>>::new();
    for model in &catalog.models {
        for artifact in model.artifacts.values() {
            primary_artifacts
                .entry(artifact.artifact_root.as_str())
                .or_default()
                .push((model, artifact));
        }
    }

    for (artifact_root, profile) in &catalog.generation_execution_profiles {
        let label = format!("generation_execution_profiles[{artifact_root}]");
        if !is_lower_hex_len(artifact_root, 64) {
            errors.push(format!("{label} key must be exact lowercase 32-byte hex"));
        }
        let bound_model = match primary_artifacts.get(artifact_root.as_str()) {
            Some(bindings) if bindings.len() == 1 => {
                let (model, artifact) = bindings[0];
                if !matches!(
                    model.model_class.as_str(),
                    DEFAULT_MODEL_CLASS | MODEL_CLASS_EMBEDDING
                ) {
                    errors.push(format!(
                        "{label} is only valid for generation-capable text or embedding models"
                    ));
                }
                if artifact.engine != profile.engine {
                    errors.push(format!(
                        "{label}.engine {} does not match bound artifact engine {}",
                        profile.engine, artifact.engine
                    ));
                }
                if let Some(binding) = artifact.openai_compatible.as_ref() {
                    if profile.max_concurrent != Some(binding.max_concurrent) {
                        errors.push(format!(
                            "{label}.max_concurrent {:?} must equal the signed openai_compatible runtime capacity {}",
                            profile.max_concurrent, binding.max_concurrent
                        ));
                    }
                }
                Some(model)
            }
            Some(bindings) => {
                errors.push(format!(
                    "{label} must resolve to exactly one primary catalog artifact root, found {}",
                    bindings.len()
                ));
                None
            }
            None => {
                errors.push(format!(
                    "{label} references an unknown primary catalog artifact root"
                ));
                None
            }
        };
        // Legacy readers must never interpret isolated workers as shared-worker dispatch.
        if profile.topology == Some(mayhem_proto::GenerationExecutionTopology::IsolatedWorkers) {
            errors.push(format!(
                "{label}.topology isolated_workers requires an authenticated execution mode's own generation_execution_profile"
            ));
        }
        validate_generation_execution_profile_values(&label, profile, bound_model, errors);
    }
}

fn validate_generation_execution_profile_values(
    label: &str,
    profile: &CatalogGenerationExecutionProfile,
    bound_model: Option<&CatalogModel>,
    errors: &mut Vec<String>,
) {
    if profile.schema_version != 1 {
        errors.push(format!("{label}.schema_version must be 1"));
    }
    if !matches!(profile.engine.as_str(), "vllm" | "openai-compatible") {
        errors.push(format!("{label}.engine must be vllm or openai-compatible"));
    }
    if !profile.independent_dispatch {
        errors.push(format!("{label}.independent_dispatch must be true"));
    }
    if profile
        .max_concurrent
        .is_some_and(|capacity| !(1..=64).contains(&capacity))
    {
        errors.push(format!(
            "{label}.max_concurrent must be between 1 and 64 when present"
        ));
    }
    if profile.engine == "openai-compatible" && profile.max_concurrent.is_none() {
        errors.push(format!(
            "{label}.max_concurrent is required for openai-compatible"
        ));
    }
    if !is_lower_hex_len(&profile.proof_sha256, 64) {
        errors.push(format!(
            "{label}.proof_sha256 must be exact lowercase 32-byte hex"
        ));
    }
    if profile.request_modalities.is_empty() {
        errors.push(format!(
            "{label}.request_modalities must contain at least one modality set"
        ));
        return;
    }

    let embedding_dispatch =
        bound_model.is_some_and(|model| model.model_class == MODEL_CLASS_EMBEDDING);
    let mut seen_sets = BTreeSet::new();
    for (set_index, modality_set) in profile.request_modalities.iter().enumerate() {
        let set_label = format!("{label}.request_modalities[{set_index}]");
        if modality_set.is_empty() {
            errors.push(format!("{set_label} must not be empty"));
            continue;
        }

        let mut normalized = BTreeSet::new();
        for modality in modality_set {
            if !valid_adapter_modality(modality) || (modality == "embedding" && !embedding_dispatch)
            {
                errors.push(format!(
                    "{set_label} contains unsupported generation modality {modality:?}"
                ));
            }
            if bound_model.is_some_and(|model| !model.adapter.modality_set.contains(modality)) {
                errors.push(format!(
                    "{set_label} contains modality {modality} not served by the bound artifact's model"
                ));
            }
            if !normalized.insert(modality.clone()) {
                errors.push(format!("{set_label} duplicates modality {modality}"));
            }
        }
        let normalized = normalized.into_iter().collect::<Vec<_>>();
        if embedding_dispatch {
            if normalized.as_slice() != ["embedding"] {
                errors.push(format!(
                    "{set_label} must contain only embedding for embedding dispatch"
                ));
            }
        } else if !normalized.iter().any(|modality| modality == "text") {
            errors.push(format!(
                "{set_label} must include text for generation dispatch"
            ));
        }
        if &normalized != modality_set {
            errors.push(format!(
                "{set_label} must be a sorted, unique normalized modality set"
            ));
        }
        if !seen_sets.insert(normalized) {
            errors.push(format!(
                "{label}.request_modalities contains a duplicate modality set"
            ));
        }
    }
}

fn validate_vllm_execution_profiles(catalog: &CatalogDocument, errors: &mut Vec<String>) {
    let mut primary_artifacts = BTreeMap::<&str, Vec<(&CatalogModel, &CatalogArtifact)>>::new();
    for model in &catalog.models {
        for artifact in model.artifacts.values() {
            primary_artifacts
                .entry(artifact.artifact_root.as_str())
                .or_default()
                .push((model, artifact));
        }
    }

    for (artifact_root, profile) in &catalog.vllm_execution_profiles {
        let label = format!("vllm_execution_profiles[{artifact_root}]");
        if !is_lower_hex_len(artifact_root, 64) {
            errors.push(format!("{label} key must be exact lowercase 32-byte hex"));
        }

        let bound_model = match primary_artifacts.get(artifact_root.as_str()) {
            Some(bindings) if bindings.len() == 1 => {
                let (model, artifact) = bindings[0];
                if artifact.engine != "vllm" {
                    errors.push(format!(
                        "{label} must bind a vllm artifact, found engine {}",
                        artifact.engine
                    ));
                }
                if artifact.engine != profile.engine {
                    errors.push(format!(
                        "{label}.engine {} does not match bound artifact engine {}",
                        profile.engine, artifact.engine
                    ));
                }
                Some(model)
            }
            Some(bindings) => {
                errors.push(format!(
                    "{label} must resolve to exactly one primary catalog artifact root, found {}",
                    bindings.len()
                ));
                None
            }
            None => {
                errors.push(format!(
                    "{label} references an unknown primary catalog artifact root"
                ));
                None
            }
        };

        validate_vllm_execution_profile_values(&label, profile, errors);
        if profile.speculative_decoding.is_some() {
            let speculative_label = format!("{label}.speculative_decoding");
            if let Some(model) = bound_model {
                if model.sampling.min_p.is_some_and(|value| value != 0.0) {
                    errors.push(format!(
                        "{speculative_label} cannot be enabled because owning model {} has an incompatible nonzero min_p sampling default",
                        model.model_id
                    ));
                }
                let incompatible_attributes = model
                    .adapter
                    .endpoint_families
                    .iter()
                    .flat_map(|contract| contract.request_attributes.iter())
                    .filter_map(|attribute| {
                        let leaf = attribute.rsplit('.').next().unwrap_or(attribute);
                        matches!(leaf, "min_p" | "logit_bias").then_some(leaf)
                    })
                    .collect::<BTreeSet<_>>();
                if !incompatible_attributes.is_empty() {
                    errors.push(format!(
                        "{speculative_label} cannot be enabled because owning model {} exposes incompatible request attribute(s): {}",
                        model.model_id,
                        incompatible_attributes.into_iter().collect::<Vec<_>>().join(", ")
                    ));
                }
            }
        }
    }
}

fn validate_vllm_execution_profile_values(
    label: &str,
    profile: &CatalogVllmExecutionProfile,
    errors: &mut Vec<String>,
) {
    if profile.schema_version != 1 {
        errors.push(format!("{label}.schema_version must be 1"));
    }
    if profile.engine != "vllm" {
        errors.push(format!("{label}.engine must be vllm"));
    }
    if let Err(error) = mayhem_engine::validate_vllm_compilation_config(
        Some(profile.enforce_eager),
        profile.compilation_mode,
        profile.cudagraph_mode.as_deref(),
    ) {
        errors.push(format!("{label}: {error}"));
    }
    validate_vllm_backend_policy(label, "linear_backend", &profile.linear_backend, errors);
    validate_vllm_backend_policy(label, "moe_backend", &profile.moe_backend, errors);
    if !is_lower_hex_len(&profile.proof_sha256, 64) {
        errors.push(format!(
            "{label}.proof_sha256 must be exact lowercase 32-byte hex"
        ));
    }
    if let Some(speculative) = &profile.speculative_decoding {
        if speculative.method != "mtp" {
            errors.push(format!("{label}.speculative_decoding.method must be mtp"));
        }
        if !(1..=MAX_VLLM_SPECULATIVE_TOKENS).contains(&speculative.num_speculative_tokens) {
            errors.push(format!(
                "{label}.speculative_decoding.num_speculative_tokens must be between 1 and {MAX_VLLM_SPECULATIVE_TOKENS}"
            ));
        }
    }
}

fn validate_vllm_execution_modes(catalog: &CatalogDocument, errors: &mut Vec<String>) {
    for (map_name, engine, roots) in catalog.execution_mode_maps() {
        for (root, modes) in roots {
            let label = format!("{map_name}[{root}]");
            if !is_lower_hex_len(root, 64) {
                errors.push(format!("{label} key must be exact lowercase 32-byte hex"));
            }
            let owners = catalog
                .models
                .iter()
                .flat_map(|model| {
                    model.artifacts.iter().filter_map(move |(name, artifact)| {
                        (artifact.artifact_root == *root).then_some((model, name, artifact))
                    })
                })
                .collect::<Vec<_>>();
            let [(model, artifact_name, artifact)] = owners.as_slice() else {
                errors.push(format!(
                    "{label} must resolve to exactly one primary catalog artifact root, found {}",
                    owners.len()
                ));
                continue;
            };
            if artifact.engine != engine {
                errors.push(format!("{label} must bind a {engine} artifact"));
            }
            if modes.is_empty() || modes.len() > 16 {
                errors.push(format!(
                    "{label} must contain between 1 and 16 execution modes"
                ));
            }
            for (mode_id, mode) in modes {
                let label = format!("{label}[{mode_id}]");
                if let Err(error) = mayhem_proto::validate_execution_mode_id(mode_id) {
                    errors.push(format!("{label}: {error}"));
                }
                if mode.schema_version != 1 {
                    errors.push(format!("{label}.schema_version must be 1"));
                }
                if mode.profile.engine() != engine {
                    errors.push(format!(
                        "{label} profile belongs in the matching engine's mode map"
                    ));
                }
                if catalog
                    .vllm_execution_modes
                    .get(root)
                    .is_some_and(|modes| modes.contains_key(mode_id))
                    && catalog
                        .managed_execution_modes
                        .get(root)
                        .is_some_and(|modes| modes.contains_key(mode_id))
                {
                    errors.push(format!(
                        "{label} mode ID is ambiguous across execution mode maps"
                    ));
                }
                validate_execution_profile(
                    &label,
                    model,
                    artifact_name,
                    artifact,
                    &mode.profile,
                    errors,
                );
                validate_mode_generation_execution_profile(&label, model, artifact, mode, errors);
                validate_execution_mode_request_policy(&label, model, mode, errors);
                if mode
                    .profile
                    .vllm()
                    .is_some_and(|profile| profile.speculative_decoding.is_some())
                    && model.sampling.min_p.is_some_and(|value| value != 0.0)
                {
                    errors.push(format!("{label} cannot inherit a nonzero min_p sampling default with speculative decoding"));
                }
                if mode.canary.set_id == model.canary.set_id
                    || !safe_execution_mode_canary_id(&mode.canary.set_id)
                {
                    errors.push(format!(
                    "{label} requires its own nonempty canary set; baseline fallback is forbidden"
                ));
                }
                if !is_lower_hex_len(&mode.canary_set_sha256, 64) {
                    errors.push(format!(
                        "{label}.canary_set_sha256 must be exact lowercase 32-byte hex"
                    ));
                }
                if mode.canary.verification_method != model.canary.verification_method
                    || mode.canary.match_min != model.canary.match_min
                    || mode.canary.verification_tolerance_bps
                        != model.canary.verification_tolerance_bps
                {
                    errors.push(format!(
                        "{label} must preserve the baseline verification method and tolerance"
                    ));
                }
                if mode.canary.verification_method == VERIFICATION_TOKEN_FINGERPRINT
                    && !mode.canary.token_prefixes.contains_key(*artifact_name)
                {
                    errors.push(format!(
                        "{label} requires its own token prefixes for {artifact_name}"
                    ));
                }
                // Validate the mode's evidence in isolation. Never fill missing results from baseline.
                let mut calibrated = (*model).clone();
                calibrated
                    .artifacts
                    .retain(|name, _| name == *artifact_name);
                calibrated.canary = mode.canary.clone();
                calibrated.modality_assessment.calibrated_fingerprints = BTreeMap::from([(
                    (*artifact_name).clone(),
                    mode.modality_fingerprints.clone(),
                )]);
                calibrated.modality_assessment.resource_profiles =
                    BTreeMap::from([((*artifact_name).clone(), mode.resource_profiles.clone())]);
                calibrated.speciality_assessment.calibrated = BTreeMap::from([(
                    (*artifact_name).clone(),
                    mode.speciality_calibrations.clone(),
                )]);
                let before = errors.len();
                validate_canary_verification(&calibrated, errors);
                let descriptors = calibrated
                    .adapter
                    .specialities
                    .iter()
                    .map(|descriptor| (descriptor.name.as_str(), descriptor))
                    .collect();
                validate_speciality_calibrations(&calibrated, &descriptors, errors);
                for error in &mut errors[before..] {
                    *error = format!("{label}: {error}");
                }
            }
        }
    }
}

fn validate_execution_profile(
    label: &str,
    model: &CatalogModel,
    artifact_name: &str,
    artifact: &CatalogArtifact,
    profile: &CatalogExecutionProfile,
    errors: &mut Vec<String>,
) {
    match profile {
        CatalogExecutionProfile::Vllm(profile) => {
            validate_vllm_execution_profile_values(label, profile, errors);
        }
        CatalogExecutionProfile::Managed(profile) => {
            if profile.schema_version != 1
                || profile.engine != "openai-compatible"
                || !matches!(profile.architecture.as_str(), "aarch64" | "x86_64")
            {
                errors.push(format!(
                    "{label} has an unsupported managed runtime profile"
                ));
            }
            if !is_lower_hex_len(&profile.proof_sha256, 64) {
                errors.push(format!(
                    "{label}.proof_sha256 must bind exact runtime evidence"
                ));
            }
            if let Err(error) = profile.runtime.validate() {
                errors.push(format!("{label}.runtime: {error}"));
            }
            let Some(baseline) = &artifact.openai_compatible else {
                errors.push(format!("{label} requires a managed baseline runtime"));
                return;
            };
            let runtime = &profile.runtime;
            if runtime.served_model != baseline.served_model
                || runtime.native_context != baseline.native_context
                || runtime.served_context > baseline.served_context
                || runtime.model_snapshot_file_count != baseline.model_snapshot_file_count
                || runtime.snapshot_manifest_sidecar != baseline.snapshot_manifest_sidecar
                || runtime.snapshot_manifest_sha256 != baseline.snapshot_manifest_sha256
                || runtime.capabilities != baseline.capabilities
            {
                errors.push(format!(
                    "{label} must preserve the baseline model, weights, contexts and capabilities"
                ));
            }
            for (name, sidecar) in &profile.sidecars {
                if artifact.sidecars.contains_key(name) {
                    errors.push(format!("{label} cannot replace baseline sidecar {name}"));
                }
                validate_artifact_sidecar(
                    &model.model_id,
                    artifact_name,
                    &model.tier,
                    name,
                    sidecar,
                    errors,
                );
            }
            let recipe = profile.sidecars.get(&runtime.runtime_recipe_sidecar);
            if recipe.is_none_or(|sidecar| sidecar.source_sha256 != runtime.runtime_recipe_sha256) {
                errors.push(format!(
                    "{label} must bind its own exact runtime recipe sidecar"
                ));
            }
        }
    }
}

fn validate_mode_generation_execution_profile(
    label: &str,
    model: &CatalogModel,
    artifact: &CatalogArtifact,
    mode: &CatalogExecutionMode,
    errors: &mut Vec<String>,
) {
    let Some(profile) = mode.generation_execution_profile.as_ref() else {
        if mode.profile.managed().is_some() {
            errors.push(format!(
                "{label} requires its own managed generation execution profile"
            ));
        }
        // Execution mode and independent dispatch are separate opt-ins.
        return;
    };
    let profile_label = format!("{label}.generation_execution_profile");
    if model.model_class != DEFAULT_MODEL_CLASS {
        errors.push(format!(
            "{profile_label} is only valid for generation-capable text models"
        ));
    }
    if artifact.engine != profile.engine {
        errors.push(format!(
            "{profile_label}.engine {} does not match bound artifact engine {}",
            profile.engine, artifact.engine
        ));
    }
    validate_generation_execution_profile_values(&profile_label, profile, Some(model), errors);
    if let Some(managed) = mode.profile.managed() {
        if profile.max_concurrent != Some(managed.runtime.max_concurrent) {
            errors.push(format!(
                "{profile_label}.max_concurrent must equal the managed runtime capacity"
            ));
        }
    }
}

fn safe_execution_mode_canary_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn validate_execution_mode_canary_files(
    catalog: &CatalogDocument,
    canaries_dir: &Path,
    errors: &mut Vec<String>,
) {
    for (map_name, _, roots) in catalog.execution_mode_maps() {
        for (root, modes) in roots {
            for (mode_id, mode) in modes {
                if !safe_execution_mode_canary_id(&mode.canary.set_id) {
                    continue; // Structural validation reports the unsafe identifier.
                }
                let path = canaries_dir.join(format!("{}.json", mode.canary.set_id));
                let label = format!("{map_name}[{root}][{mode_id}]");
                let canary = match fs::read(&path) {
                    Ok(bytes) => {
                        let digest = format!("{:x}", Sha256::digest(&bytes));
                        if digest != mode.canary_set_sha256 {
                            errors.push(format!(
                                "{label} canary input bytes do not match canary_set_sha256"
                            ));
                        }
                        match serde_json::from_slice::<CanarySet>(&bytes) {
                            Ok(canary) => canary,
                            Err(error) => {
                                errors.push(format!("{label} cannot parse mode canary: {error}"));
                                continue;
                            }
                        }
                    }
                    Err(error) => {
                        errors.push(format!("{label} cannot read mode canary: {error}"));
                        continue;
                    }
                };
                validate_canary_set_contents(&canary, &mode.canary.set_id, errors);
                if mode.canary.verification_method == VERIFICATION_TOKEN_FINGERPRINT {
                    let prompt_ids = canary
                        .prompts
                        .iter()
                        .map(|prompt| &prompt.id)
                        .collect::<BTreeSet<_>>();
                    for prefixes in mode.canary.token_prefixes.values() {
                        if prefixes.keys().collect::<BTreeSet<_>>() != prompt_ids {
                            errors.push(format!(
                            "{label} token prefixes must cover exactly its own canary prompt IDs"
                        ));
                        }
                    }
                    for calibration in mode
                        .speciality_calibrations
                        .values()
                        .flat_map(|levels| levels.values())
                    {
                        if calibration
                            .token_prefixes
                            .keys()
                            .any(|id| !prompt_ids.contains(id))
                        {
                            errors.push(format!("{label} speciality evidence references a prompt outside its canary set"));
                        }
                    }
                }
                if let Some(model) = catalog.models.iter().find(|model| {
                    model
                        .artifacts
                        .values()
                        .any(|artifact| artifact.artifact_root == *root)
                }) {
                    let mut effective = model.clone();
                    effective.canary = mode.canary.clone();
                    validate_canary_modality_coverage(&canary, &effective, errors);
                }
            }
        }
    }
}

fn validate_execution_mode_request_policy(
    label: &str,
    model: &CatalogModel,
    mode: &CatalogExecutionMode,
    errors: &mut Vec<String>,
) {
    let mut families = BTreeSet::new();
    if mode.requests.endpoint_families.is_empty() {
        errors.push(format!("{label}.requests must declare an endpoint family"));
    }
    for restricted in &mode.requests.endpoint_families {
        if !families.insert(&restricted.family) {
            errors.push(format!(
                "{label}.requests duplicates family {}",
                restricted.family
            ));
        }
        let Some(baseline) = model
            .adapter
            .endpoint_families
            .iter()
            .find(|contract| contract.family == restricted.family)
        else {
            errors.push(format!(
                "{label}.requests references unsupported family {}",
                restricted.family
            ));
            continue;
        };
        if !restricted.response_attributes.is_empty()
            || !restricted.required_response_attributes.is_empty()
            || !restricted.response_attribute_specs.is_empty()
            || !restricted.interaction_groups.is_empty()
            || !restricted.speciality_mappings.is_empty()
            || !restricted.required_request_attributes.is_empty()
        {
            errors.push(format!(
                "{label}.requests may only restrict existing request attribute values"
            ));
        }
        let attributes = restricted
            .request_attributes
            .iter()
            .collect::<BTreeSet<_>>();
        if attributes.len() != restricted.request_attributes.len()
            || attributes != restricted.request_attribute_specs.keys().collect()
        {
            errors.push(format!(
                "{label}.requests must declare each restricted attribute exactly once"
            ));
        }
        for (path, spec) in &restricted.request_attribute_specs {
            let Some(standard) = baseline
                .request_attribute_specs
                .get(path)
                .filter(|_| baseline.request_attributes.contains(path))
            else {
                errors.push(format!(
                    "{label}.requests references unsupported attribute {path}"
                ));
                continue;
            };
            if spec.default.is_some() {
                errors.push(format!(
                    "{label}.requests cannot replace the default for {path}"
                ));
            }
            validate_endpoint_attribute_spec(
                label,
                &restricted.family,
                "mode",
                path,
                spec,
                standard,
                errors,
            );
        }
        if mode
            .profile
            .vllm()
            .is_some_and(|profile| profile.speculative_decoding.is_some())
        {
            for path in &baseline.request_attributes {
                let leaf = path.rsplit('.').next().unwrap_or(path);
                let safe = match leaf {
                    "min_p" => restricted
                        .request_attribute_specs
                        .get(path)
                        .is_some_and(|spec| {
                            spec.minimum == Some(0.0)
                                && spec.maximum == Some(0.0)
                                && spec.value_types.iter().all(|kind| {
                                    matches!(
                                        kind,
                                        EndpointValueType::Number | EndpointValueType::Integer
                                    )
                                })
                        }),
                    "logit_bias" => {
                        restricted
                            .request_attribute_specs
                            .get(path)
                            .is_some_and(|spec| {
                                !spec.enum_values.is_empty()
                                    && spec.enum_values.iter().all(|value| {
                                        value.is_null()
                                            || value.as_object().is_some_and(|map| map.is_empty())
                                    })
                            })
                    }
                    _ => continue,
                };
                if !safe {
                    errors.push(format!(
                        "{label}.requests must exclude speculative-incompatible values of {path}"
                    ));
                }
            }
        }
    }
}

fn validate_vllm_backend_policy(
    profile_label: &str,
    field: &str,
    value: &str,
    errors: &mut Vec<String>,
) {
    if !matches!(value, "auto" | "cutlass") {
        errors.push(format!(
            "{profile_label}.{field} must be one of auto, cutlass"
        ));
    }
}

fn validate_catalog_attestation_authority(
    authority: &CatalogAttestationAuthority,
    errors: &mut Vec<String>,
) {
    if let Err(err) = validate_catalog_attestation_authority_canonical(authority) {
        errors.push(format!("{err:#}"));
    }
}

pub(crate) fn validate_catalog_attestation_authority_canonical(
    authority: &CatalogAttestationAuthority,
) -> Result<()> {
    AttestationPolicyChain::from_catalog_records(
        authority.attestation_policy_chain.clone(),
        authority.enclave_attestation_bindings.clone(),
    )
    .map_err(anyhow::Error::msg)
    .context("invalid catalog attestation authority")?;

    if let Some(policies) = authority.attestation_policy_chain.as_ref() {
        for (policy_index, policy) in policies.iter().enumerate() {
            for reference in &policy.trust_data {
                if reference.source.is_none() {
                    bail!(
                        "catalog attestation_policy_chain[{policy_index}] trust data {} has no canonical HTTPS source",
                        reference.id
                    );
                }
            }
        }
    }
    Ok(())
}

fn validated_catalog_attestation_authority(
    catalog_bytes: &[u8],
) -> (CatalogAttestationAuthority, Vec<String>) {
    let mut errors = Vec::new();
    let authority = match serde_json::from_slice::<CatalogAttestationAuthority>(catalog_bytes) {
        Ok(authority) => authority,
        Err(err) => {
            errors.push(format!("invalid catalog attestation authority: {err}"));
            return (CatalogAttestationAuthority::default(), errors);
        }
    };
    validate_catalog_attestation_authority(&authority, &mut errors);
    if errors.is_empty() {
        (authority, errors)
    } else {
        (CatalogAttestationAuthority::default(), errors)
    }
}

pub(crate) fn validate_catalog_attestation_authority_bytes(catalog_bytes: &[u8]) -> Result<()> {
    let authority = serde_json::from_slice::<CatalogAttestationAuthority>(catalog_bytes)
        .context("invalid catalog attestation authority")?;
    validate_catalog_attestation_authority_canonical(&authority)
}

fn validate_model(model: &CatalogModel, errors: &mut Vec<String>) {
    let future_model = model_targets_newer_app(model);
    if model.model_id.trim().is_empty() {
        errors.push("model_id is required".to_owned());
    }
    if !valid_model_class(&model.model_class) {
        errors.push(format!(
            "{} has unsupported model_class {}",
            model.model_id, model.model_class
        ));
    }
    if model.family.trim().is_empty() {
        errors.push(format!("{} has empty family", model.model_id));
    }
    if model.params_b <= 0.0 {
        errors.push(format!("{} params_b must be positive", model.model_id));
    }
    if let Some(min_app_version) = &model.min_app_version {
        if semver::Version::parse(min_app_version.trim()).is_err() {
            errors.push(format!(
                "{} min_app_version must be a semantic version like 0.1.0",
                model.model_id
            ));
        }
    }
    validate_source(
        &model.model_id,
        "provenance.source",
        &model.provenance.source,
        errors,
    );
    if model.provenance.conversion.is_empty() {
        errors.push(format!(
            "{} must include at least one provenance conversion",
            model.model_id
        ));
    }
    for conversion in &model.provenance.conversion {
        if conversion.tool.trim().is_empty() || conversion.method.trim().is_empty() {
            errors.push(format!(
                "{} has incomplete conversion provenance",
                model.model_id
            ));
        }
        if !is_hex_len(&conversion.input_sha256, 64) || !is_hex_len(&conversion.output_sha256, 64) {
            errors.push(format!(
                "{} conversion hashes must be 32-byte hex",
                model.model_id
            ));
        }
    }
    if model.provenance.license.trim().is_empty() {
        errors.push(format!("{} license is required", model.model_id));
    }
    if !is_hex_len(&model.provenance.license_sha256, 64) {
        errors.push(format!(
            "{} license_sha256 must be 32-byte hex",
            model.model_id
        ));
    }
    if model.artifacts.is_empty() {
        errors.push(format!(
            "{} must include at least one artifact",
            model.model_id
        ));
    }
    for (name, artifact) in &model.artifacts {
        validate_artifact_with_engine_policy(
            &model.model_id,
            &model.tier,
            name,
            artifact,
            !future_model,
            errors,
        );
        if let Some(binding) = artifact.openai_compatible.as_ref() {
            if u64::from(binding.native_context) != model.caps.ctx_max {
                errors.push(format!(
                    "{}/{} openai_compatible.native_context {} must equal caps.ctx_max {}",
                    model.model_id, name, binding.native_context, model.caps.ctx_max
                ));
            }
            for (capability, advertised) in [
                ("tools", model.caps.tools),
                ("json", model.caps.json),
                ("image", model.caps.vision || model.caps.image),
                ("video", model_has_input_modality(model, "video")),
            ] {
                if advertised != binding.capabilities.contains(capability) {
                    errors.push(format!(
                        "{}/{} openai_compatible capability {capability} must match model caps",
                        model.model_id, name
                    ));
                }
            }
        }
    }
    if model.caps.ctx_max == 0 {
        errors.push(format!("{} caps.ctx_max must be positive", model.model_id));
    }
    if model.caps.vision && model.family.trim().is_empty() {
        errors.push(format!(
            "{} vision model must declare a family",
            model.model_id
        ));
    }
    validate_model_caps_modalities(model, errors);
    validate_model_modality_assessment(model, errors);
    validate_model_adapter(model, errors);
    validate_comfy_workflow_policy(model, errors);
    validate_chatterbox_endpoint_surface(model, errors);
    validate_stable_diffusion_endpoint_ranges(model, errors);
    validate_model_specialities(model, errors);
    validate_model_sampling(model, errors);
    let _ = (model.caps.tools, model.caps.json);
    if model.requirements.min_ram_gb == 0 {
        errors.push(format!(
            "{} requirements.min_ram_gb must be positive",
            model.model_id
        ));
    }
    if model.requirements.backends.is_empty() {
        errors.push(format!(
            "{} requirements.backends must not be empty",
            model.model_id
        ));
    }
    let artifact_engines = model
        .artifacts
        .values()
        .map(|artifact| artifact.engine.as_str())
        .collect::<BTreeSet<_>>();
    let requirement_backends = model
        .requirements
        .backends
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    for engine in &artifact_engines {
        if !requirement_backends.contains(engine) {
            errors.push(format!(
                "{} artifact engine {} is missing from requirements.backends",
                model.model_id, engine
            ));
        }
    }
    for backend in &requirement_backends {
        if !artifact_engines.contains(backend) {
            errors.push(format!(
                "{} requirements.backends references unused backend {}",
                model.model_id, backend
            ));
        }
    }
    let _ = (
        model.requirements.min_vram_gb_full_offload,
        &model.requirements.cpu_flags,
    );
    if model.canary.set_id.trim().is_empty() {
        errors.push(format!("{} canary.set_id is required", model.model_id));
    }
    if !(0.0..=1.0).contains(&model.canary.match_min) || model.canary.match_min == 0.0 {
        errors.push(format!(
            "{} canary.match_min must be in (0, 1]",
            model.model_id
        ));
    }
    validate_canary_verification(model, errors);
    if model.price_ref_au.denom != "au_usd" {
        errors.push(format!(
            "{} price_ref_au.denom must be au_usd",
            model.model_id
        ));
    }
    validate_price_ref(model, errors);
}

fn validate_comfy_workflow_policy(model: &CatalogModel, errors: &mut Vec<String>) {
    if let Some(media) = &model.workflow_media {
        match model.workflow.as_ref() {
            Some(policy) => {
                if let Err(err) = media.validate(policy) {
                    errors.push(format!("{} {err}", model.model_id));
                }
            }
            None => errors.push(format!(
                "{} workflow_media requires signed workflow policy",
                model.model_id
            )),
        }
    }
    let has_comfy_endpoint = model
        .adapter
        .endpoint_families
        .iter()
        .any(|contract| contract.family == mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS);
    match (&model.workflow, has_comfy_endpoint) {
        (Some(policy), true) => {
            if let Err(err) = policy.derivation_policy() {
                errors.push(format!(
                    "{} workflow policy is invalid: {err}",
                    model.model_id
                ));
            }
            if let Some(runtime_id) = policy.runtime_id.as_deref() {
                if runtime_id.trim().is_empty() {
                    errors.push(format!(
                        "{} workflow.runtime_id must not be empty",
                        model.model_id
                    ));
                }
            }
            if let Some(outcome_class) = policy.outcome_class.as_deref() {
                if outcome_class.trim().is_empty() {
                    errors.push(format!(
                        "{} workflow.outcome_class must not be empty",
                        model.model_id
                    ));
                }
            }
            if let Some(inventory_root) = policy.inventory_root.as_deref() {
                if !is_hex_len(inventory_root, 64) {
                    errors.push(format!(
                        "{} workflow.inventory_root must be a 32-byte hex digest",
                        model.model_id
                    ));
                }
            }
            if let Some(definition) = policy.outcome_class_definition.as_ref() {
                validate_comfy_outcome_class_definition_binding(model, definition, errors);
            }
        }
        (None, true) => errors.push(format!(
            "{} endpoint family {} requires signed workflow policy",
            model.model_id,
            mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS
        )),
        (Some(_), false) => errors.push(format!(
            "{} declares workflow policy without endpoint family {}",
            model.model_id,
            mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS
        )),
        (None, false) => {}
    }
}

fn validate_comfy_outcome_class_definition_binding(
    model: &CatalogModel,
    definition: &Value,
    errors: &mut Vec<String>,
) {
    let Some(object) = definition.as_object() else {
        errors.push(format!(
            "{} workflow.outcome_class_definition must be a JSON object",
            model.model_id
        ));
        return;
    };
    let class_id = object.get("class_id").and_then(Value::as_str);
    if class_id != Some(model.model_id.as_str()) {
        errors.push(format!(
            "{} workflow.outcome_class_definition.class_id must match model_id",
            model.model_id
        ));
    }
    let Some(artifact) = model.artifacts.get("workflow-class") else {
        errors.push(format!(
            "{} workflow.outcome_class_definition requires a workflow-class artifact",
            model.model_id
        ));
        return;
    };
    match mayhem_proto::comfy_outcome_class_definition_hash(definition) {
        Ok(hash) if hash == artifact.artifact_root => {}
        Ok(hash) => errors.push(format!(
            "{} workflow.outcome_class_definition hash {hash} does not match workflow-class artifact_root {}",
            model.model_id, artifact.artifact_root
        )),
        Err(err) => errors.push(format!(
            "{} workflow.outcome_class_definition is not stable-serializable: {err}",
            model.model_id
        )),
    }
    if let Some(expected_sha256) = artifact.source_sha256.as_deref() {
        match mayhem_proto::stable_json_bytes(definition) {
            Ok(bytes) => {
                let mut hasher = Sha256::new();
                hasher.update(&bytes);
                let actual = hex_encode_lower(&hasher.finalize());
                if actual != expected_sha256 {
                    errors.push(format!(
                        "{} workflow.outcome_class_definition sha256 {actual} does not match workflow-class source_sha256 {expected_sha256}",
                        model.model_id
                    ));
                }
            }
            Err(err) => errors.push(format!(
                "{} workflow.outcome_class_definition cannot be hashed: {err}",
                model.model_id
            )),
        }
    }
}

fn hex_encode_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn model_targets_newer_app(model: &CatalogModel) -> bool {
    let Some(required) = model
        .min_app_version
        .as_deref()
        .and_then(|value| semver::Version::parse(value.trim()).ok())
    else {
        return false;
    };
    let Ok(installed) = semver::Version::parse(env!("CARGO_PKG_VERSION")) else {
        return false;
    };
    required > installed
}

fn validate_chatterbox_endpoint_surface(model: &CatalogModel, errors: &mut Vec<String>) {
    if !model
        .artifacts
        .values()
        .any(|artifact| artifact.engine == "chatterbox")
    {
        return;
    }

    let expected_families = BTreeSet::from([
        mayhem_proto::ENDPOINT_OPENAI_AUDIO_SPEECH,
        mayhem_proto::ENDPOINT_HF_TEXT_TO_SPEECH,
    ]);
    let actual_families = model
        .adapter
        .endpoint_families
        .iter()
        .map(|contract| contract.family.as_str())
        .collect::<BTreeSet<_>>();
    if actual_families != expected_families {
        errors.push(format!(
            "{} chatterbox artifacts must expose exactly openai_audio_speech and hf_text_to_speech",
            model.model_id
        ));
    }

    for contract in &model.adapter.endpoint_families {
        let (request_attributes, required_request_attributes) = match contract.family.as_str() {
            mayhem_proto::ENDPOINT_OPENAI_AUDIO_SPEECH => (
                CHATTERBOX_OPENAI_REQUEST_ATTRIBUTES,
                CHATTERBOX_OPENAI_REQUIRED_REQUEST_ATTRIBUTES,
            ),
            mayhem_proto::ENDPOINT_HF_TEXT_TO_SPEECH => (
                CHATTERBOX_HF_REQUEST_ATTRIBUTES,
                CHATTERBOX_HF_REQUIRED_REQUEST_ATTRIBUTES,
            ),
            _ => continue,
        };
        validate_chatterbox_attribute_set(
            model,
            contract,
            "request_attributes",
            &contract.request_attributes,
            request_attributes,
            errors,
        );
        validate_chatterbox_attribute_set(
            model,
            contract,
            "required_request_attributes",
            &contract.required_request_attributes,
            required_request_attributes,
            errors,
        );
        validate_chatterbox_attribute_set(
            model,
            contract,
            "response_attributes",
            &contract.response_attributes,
            CHATTERBOX_RESPONSE_ATTRIBUTES,
            errors,
        );
        validate_chatterbox_attribute_set(
            model,
            contract,
            "required_response_attributes",
            &contract.required_response_attributes,
            CHATTERBOX_RESPONSE_ATTRIBUTES,
            errors,
        );

        let (voice_path, response_format_path, controls) = match contract.family.as_str() {
            mayhem_proto::ENDPOINT_OPENAI_AUDIO_SPEECH => (
                "voice",
                Some("response_format"),
                CHATTERBOX_OPENAI_CONTROL_SPECS,
            ),
            mayhem_proto::ENDPOINT_HF_TEXT_TO_SPEECH => {
                ("parameters.voice", None, CHATTERBOX_HF_CONTROL_SPECS)
            }
            _ => unreachable!(),
        };
        validate_chatterbox_singleton_string_spec(
            model, contract, voice_path, "default", true, errors,
        );
        if let Some(path) = response_format_path {
            validate_chatterbox_singleton_string_spec(model, contract, path, "wav", true, errors);
        }
        for (path, value_type, default, minimum, maximum) in controls {
            validate_chatterbox_numeric_spec(
                model,
                contract,
                path,
                *value_type,
                *default,
                *minimum,
                *maximum,
                errors,
            );
        }
    }

    if let Some(openai) = model
        .adapter
        .endpoint_families
        .iter()
        .find(|contract| contract.family == mayhem_proto::ENDPOINT_OPENAI_AUDIO_SPEECH)
    {
        validate_chatterbox_singleton_string_spec(
            model,
            openai,
            "model",
            &model.model_id,
            false,
            errors,
        );
    }
}

fn validate_chatterbox_attribute_set(
    model: &CatalogModel,
    contract: &EndpointFamilyContract,
    label: &str,
    actual: &[String],
    expected: &[&str],
    errors: &mut Vec<String>,
) {
    let actual = actual.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let expected = expected.iter().copied().collect::<BTreeSet<_>>();
    if actual != expected {
        errors.push(format!(
            "{} chatterbox endpoint family {} {label} must match the calibrated surface exactly",
            model.model_id, contract.family
        ));
    }
}

fn validate_chatterbox_singleton_string_spec(
    model: &CatalogModel,
    contract: &EndpointFamilyContract,
    path: &str,
    value: &str,
    has_default: bool,
    errors: &mut Vec<String>,
) {
    let Some(spec) = contract.request_attribute_specs.get(path) else {
        return;
    };
    let value = Value::String(value.to_owned());
    let expected_default = has_default.then_some(&value);
    if spec.value_types != [EndpointValueType::String]
        || spec.enum_values != [value.clone()]
        || spec.default.as_ref() != expected_default
        || spec.calibration_values != [value]
    {
        errors.push(format!(
            "{} chatterbox endpoint family {} request spec {path} must expose only its calibrated fixed value",
            model.model_id, contract.family
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_chatterbox_numeric_spec(
    model: &CatalogModel,
    contract: &EndpointFamilyContract,
    path: &str,
    value_type: EndpointValueType,
    default: f64,
    minimum: f64,
    maximum: f64,
    errors: &mut Vec<String>,
) {
    let Some(spec) = contract.request_attribute_specs.get(path) else {
        return;
    };
    if spec.value_types != [value_type]
        || spec.default.as_ref().and_then(Value::as_f64) != Some(default)
        || spec.minimum != Some(minimum)
        || spec.maximum != Some(maximum)
        || !spec.enum_values.is_empty()
        || spec.calibration_values.len() != 1
        || spec.calibration_values[0].as_f64() != Some(default)
    {
        errors.push(format!(
            "{} chatterbox endpoint family {} request spec {path} must match the calibrated type, default, and range",
            model.model_id, contract.family
        ));
    }
}

fn validate_stable_diffusion_endpoint_ranges(model: &CatalogModel, errors: &mut Vec<String>) {
    for (artifact_name, artifact) in &model.artifacts {
        let Some(config) = artifact.stable_diffusion_cpp else {
            continue;
        };
        for (family, steps_path, guidance_path) in [
            (
                mayhem_proto::ENDPOINT_OPENAI_IMAGE_GENERATIONS,
                "steps",
                "cfg_scale",
            ),
            (
                mayhem_proto::ENDPOINT_HF_TEXT_TO_IMAGE,
                "parameters.num_inference_steps",
                "parameters.guidance_scale",
            ),
        ] {
            let Some(contract) = model
                .adapter
                .endpoint_families
                .iter()
                .find(|contract| contract.family == family)
            else {
                continue;
            };
            validate_stable_diffusion_mapped_range(
                &model.model_id,
                artifact_name,
                family,
                steps_path,
                contract.request_attribute_specs.get(steps_path),
                f64::from(config.steps_offset),
                1.0,
                150.0,
                errors,
            );
            validate_stable_diffusion_mapped_range(
                &model.model_id,
                artifact_name,
                family,
                guidance_path,
                contract.request_attribute_specs.get(guidance_path),
                f64::from(config.guidance_scale_offset),
                0.0,
                50.0,
                errors,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_stable_diffusion_mapped_range(
    model_id: &str,
    artifact_name: &str,
    family: &str,
    path: &str,
    spec: Option<&mayhem_proto::EndpointAttributeSpec>,
    offset: f64,
    engine_minimum: f64,
    engine_maximum: f64,
    errors: &mut Vec<String>,
) {
    let Some(spec) = spec else {
        return;
    };
    let Some(minimum) = spec.minimum else {
        errors.push(format!(
            "{model_id}/{artifact_name} endpoint family {family} {path} needs a signed minimum"
        ));
        return;
    };
    let Some(maximum) = spec.maximum else {
        errors.push(format!(
            "{model_id}/{artifact_name} endpoint family {family} {path} needs a signed maximum"
        ));
        return;
    };
    if minimum + offset < engine_minimum || maximum + offset > engine_maximum {
        errors.push(format!(
            "{model_id}/{artifact_name} endpoint family {family} {path} range {minimum}..={maximum} with backend offset {offset} exceeds stable-diffusion.cpp range {engine_minimum}..={engine_maximum}"
        ));
    }
}

fn validate_model_sampling(model: &CatalogModel, errors: &mut Vec<String>) {
    validate_sampling_fields(&model.model_id, &model.sampling, errors);
    for (effort, sampling) in &model.sampling.reasoning_effort_overrides {
        if !model.adapter.specialities.iter().any(|descriptor| {
            descriptor.name == "reasoning_effort"
                && descriptor.levels.iter().any(|level| level.name == *effort)
        }) || sampling.is_empty()
            || !sampling.reasoning_effort_overrides.is_empty()
            || sampling.repeat_penalty_adjustable
        {
            errors.push(format!(
                "{} invalid sampling.reasoning_effort_overrides.{effort}",
                model.model_id
            ));
        }
        validate_sampling_fields(
            &format!("{} reasoning effort {effort}", model.model_id),
            sampling,
            errors,
        );
    }
}

fn validate_sampling_fields(
    model_id: &str,
    sampling: &CatalogSamplingProfile,
    errors: &mut Vec<String>,
) {
    if sampling
        .temperature
        .is_some_and(|value| !value.is_finite() || !(0.0..=2.0).contains(&value))
    {
        errors.push(format!(
            "{} sampling.temperature must be finite and between 0 and 2",
            model_id
        ));
    }
    if sampling
        .top_p
        .is_some_and(|value| !value.is_finite() || value <= 0.0 || value > 1.0)
    {
        errors.push(format!(
            "{} sampling.top_p must be finite and in (0, 1]",
            model_id
        ));
    }
    if sampling
        .top_k
        .is_some_and(|value| !(0..=1_000_000).contains(&value))
    {
        errors.push(format!(
            "{} sampling.top_k must be between 0 and 1000000",
            model_id
        ));
    }
    if sampling
        .min_p
        .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
    {
        errors.push(format!(
            "{} sampling.min_p must be finite and between 0 and 1",
            model_id
        ));
    }
    if sampling
        .repeat_penalty
        .is_some_and(|value| !value.is_finite() || value <= 0.0 || value > 10.0)
    {
        errors.push(format!(
            "{} sampling.repeat_penalty must be finite and in (0, 10]",
            model_id
        ));
    }
    if sampling
        .frequency_penalty
        .is_some_and(|value| !value.is_finite() || !(-2.0..=2.0).contains(&value))
    {
        errors.push(format!(
            "{} sampling.frequency_penalty must be finite and between -2 and 2",
            model_id
        ));
    }
    if sampling
        .presence_penalty
        .is_some_and(|value| !value.is_finite() || !(-2.0..=2.0).contains(&value))
    {
        errors.push(format!(
            "{} sampling.presence_penalty must be finite and between -2 and 2",
            model_id
        ));
    }
}

fn validate_model_modality_assessment(model: &CatalogModel, errors: &mut Vec<String>) {
    let assessment = &model.modality_assessment;
    if assessment.detected.is_empty() || assessment.detected.len() > 8 {
        errors.push(format!(
            "{} modality_assessment.detected must have 1..=8 entries",
            model.model_id
        ));
    }
    if assessment.evidence.is_empty()
        || assessment
            .evidence
            .iter()
            .any(|entry| entry.trim().is_empty())
    {
        errors.push(format!(
            "{} modality_assessment.evidence must contain non-empty detection evidence",
            model.model_id
        ));
    }

    let mut detected = BTreeSet::new();
    for modality in &assessment.detected {
        if !valid_adapter_modality(modality) {
            errors.push(format!(
                "{} modality_assessment.detected entry is unsupported: {}",
                model.model_id, modality
            ));
        }
        if !detected.insert(modality.as_str()) {
            errors.push(format!(
                "{} modality_assessment.detected duplicates {}",
                model.model_id, modality
            ));
        }
    }

    let enabled = model
        .adapter
        .modality_set
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    for modality in &enabled {
        if !detected.contains(modality) {
            errors.push(format!(
                "{} adapter.modality_set enables {} without modality assessment evidence",
                model.model_id, modality
            ));
        }
    }
    for modality in detected.difference(&enabled) {
        errors.push(format!(
            "{} detected modality {} must be enabled; modality exclusion is forbidden",
            model.model_id, modality
        ));
    }
}

fn validate_price_ref(model: &CatalogModel, errors: &mut Vec<String>) {
    if model.model_class == MODEL_CLASS_DECISION {
        if model.price_ref_au.rate_map.is_empty() {
            if model.price_ref_au.in_per_1k == 0 || model.price_ref_au.out_per_1k == 0 {
                errors.push(format!(
                    "{} decision pricing requires positive input and output token rates",
                    model.model_id
                ));
            }
        } else {
            validate_price_rate_map(model, errors);
            validate_required_modality_price_units(model, errors);
        }
        if model.price_ref_au.per_req_au != 0 || model.price_ref_au.min_session_au != 0 {
            errors.push(format!(
                "{} decision pricing must use token rates without a fixed or minimum fee",
                model.model_id
            ));
        }
        return;
    }
    if !model.price_ref_au.rate_map.is_empty() {
        validate_price_rate_map(model, errors);
        validate_required_modality_price_units(model, errors);
        return;
    }
    if model.price_ref_au.in_per_1k == 0 {
        errors.push(format!(
            "{} price_ref_au.in_per_1k must be positive",
            model.model_id
        ));
    }
    if model.model_class != "embedding" && model.price_ref_au.out_per_1k == 0 {
        errors.push(format!(
            "{} price_ref_au.out_per_1k must be positive for non-embedding models",
            model.model_id
        ));
    }
}

fn validate_required_modality_price_units(model: &CatalogModel, errors: &mut Vec<String>) {
    let mut required = BTreeSet::new();
    match model.model_class.as_str() {
        DEFAULT_MODEL_CLASS | MODEL_CLASS_DECISION => {
            required.insert("input_token");
            required.insert("output_token");
        }
        "embedding" => {
            required.insert("input_token");
        }
        "image-generation" => {
            required.insert("image");
            required.insert("step");
        }
        "video-generation" => {
            required.insert("video_second");
            required.insert("frame");
        }
        "tts" | "audio-generation" | "music-generation" => {
            required.insert("input_character");
            required.insert("audio_second");
        }
        "stt" => {
            required.insert("audio_second");
        }
        _ => {}
    }
    let units = model
        .price_ref_au
        .rate_map
        .iter()
        .map(|entry| entry.unit.as_str())
        .collect::<BTreeSet<_>>();
    for unit in required.difference(&units) {
        errors.push(format!(
            "{} price_ref_au.rate_map is missing required modality unit {}",
            model.model_id, unit
        ));
    }
    if model.model_class == DEFAULT_MODEL_CLASS {
        for forbidden in ["image", "step", "audio_second", "video_second", "frame"] {
            if units.contains(forbidden) {
                errors.push(format!(
                    "{} multimodal LLM media input is billed through input_token; rate_map must not include separate {} charges",
                    model.model_id, forbidden
                ));
            }
        }
    }
}

fn validate_price_rate_map(model: &CatalogModel, errors: &mut Vec<String>) {
    let mut units = BTreeSet::new();
    let allowed_units: &[&str] = match model.model_class.as_str() {
        MODEL_CLASS_IMAGE_GENERATION => &[USAGE_IMAGE, USAGE_STEP],
        MODEL_CLASS_VIDEO_GENERATION => &[USAGE_VIDEO_SECOND, USAGE_FRAME],
        MODEL_CLASS_EMBEDDING => &[USAGE_INPUT_TOKEN, "embedding"],
        MODEL_CLASS_STT => &[USAGE_AUDIO_SECOND],
        MODEL_CLASS_TTS | MODEL_CLASS_AUDIO_GENERATION | MODEL_CLASS_MUSIC_GENERATION => {
            &[USAGE_INPUT_CHARACTER, USAGE_AUDIO_SECOND]
        }
        MODEL_CLASS_WORKFLOW => &[
            USAGE_MEGAPIXEL_STEP,
            USAGE_MEGAPIXEL,
            USAGE_PIXEL_FRAME,
            USAGE_COMPUTE_SECOND,
            USAGE_AUDIO_SECOND,
            USAGE_INPUT_CHARACTER,
            USAGE_FRAME,
            USAGE_IMAGE,
            USAGE_STEP,
            USAGE_VIDEO_SECOND,
        ],
        MODEL_CLASS_DECISION => &["input_token", "output_token"],
        _ => &["input_token", "cached_input_token", "output_token"],
    };
    for entry in &model.price_ref_au.rate_map {
        if entry.unit.trim().is_empty() {
            errors.push(format!(
                "{} price_ref_au.rate_map unit is required",
                model.model_id
            ));
            continue;
        }
        if !units.insert(entry.unit.as_str()) {
            errors.push(format!(
                "{} price_ref_au.rate_map duplicates unit {}",
                model.model_id, entry.unit
            ));
        }
        if !allowed_units.contains(&entry.unit.as_str()) {
            errors.push(format!(
                "{} price_ref_au.rate_map unit {} is not allowed for model_class {}",
                model.model_id, entry.unit, model.model_class
            ));
        }
        if entry.per_unit_au == 0 {
            errors.push(format!(
                "{} price_ref_au.rate_map {} per_unit_au must be positive",
                model.model_id, entry.unit
            ));
        }
        if entry.granularity == 0 {
            errors.push(format!(
                "{} price_ref_au.rate_map {} granularity must be positive",
                model.model_id, entry.unit
            ));
        }
    }

    let required_units: Vec<&str> = match model.model_class.as_str() {
        MODEL_CLASS_IMAGE_GENERATION => vec![USAGE_IMAGE, USAGE_STEP],
        MODEL_CLASS_VIDEO_GENERATION => vec![USAGE_VIDEO_SECOND, USAGE_FRAME],
        MODEL_CLASS_EMBEDDING => vec![USAGE_INPUT_TOKEN],
        MODEL_CLASS_STT => vec![USAGE_AUDIO_SECOND],
        MODEL_CLASS_TTS | MODEL_CLASS_AUDIO_GENERATION | MODEL_CLASS_MUSIC_GENERATION => {
            vec![USAGE_INPUT_CHARACTER, USAGE_AUDIO_SECOND]
        }
        MODEL_CLASS_WORKFLOW => model
            .workflow
            .as_ref()
            .and_then(|policy| policy.pricing_unit.as_deref())
            .into_iter()
            .collect(),
        MODEL_CLASS_DECISION => vec![USAGE_INPUT_TOKEN, USAGE_OUTPUT_TOKEN],
        _ => vec![USAGE_INPUT_TOKEN, USAGE_OUTPUT_TOKEN],
    };
    for unit in required_units {
        if !units.contains(unit) {
            errors.push(format!(
                "{} price_ref_au.rate_map missing required unit {}",
                model.model_id, unit
            ));
        }
    }
}

fn validate_canary_verification(model: &CatalogModel, errors: &mut Vec<String>) {
    let method = model.canary.verification_method.as_str();
    if !valid_canary_verification_method(method) {
        errors.push(format!(
            "{} canary.verification_method is unsupported: {}",
            model.model_id, method
        ));
        return;
    }
    if !canary_verification_method_allowed_for_class(&model.model_class, method) {
        errors.push(format!(
            "{} canary.verification_method {} is not allowed for model_class {}",
            model.model_id, method, model.model_class
        ));
    }
    if model.tier == "launch" {
        if let Some(required_method) = required_launch_output_canary_method(&model.model_class) {
            if method != required_method {
                errors.push(format!(
                    "{} launch model_class {} requires output canary method {}, not {}",
                    model.model_id, model.model_class, required_method, method
                ));
            }
        }
    }
    if let Some(tolerance_bps) = model.canary.verification_tolerance_bps {
        if tolerance_bps > 10_000 {
            errors.push(format!(
                "{} canary.verification_tolerance_bps must be between 0 and 10000",
                model.model_id
            ));
        }
    }
    match method {
        VERIFICATION_TOKEN_FINGERPRINT => validate_token_fingerprint_canary(model, errors),
        VERIFICATION_SEED_PERCEPTUAL_HASH => validate_seed_perceptual_hash_canary(model, errors),
        VERIFICATION_EMBEDDING_COSINE => validate_embedding_cosine_canary(model, errors),
        VERIFICATION_TRANSCRIPT_MATCH => validate_transcript_match_canary(model, errors),
        VERIFICATION_AUDIO_FINGERPRINT => validate_audio_fingerprint_canary(model, errors),
        VERIFICATION_VIDEO_AV_FINGERPRINT => validate_video_av_fingerprint_canary(model, errors),
        VERIFICATION_DECISION_FINGERPRINT => validate_decision_fingerprint_canary(model, errors),
        VERIFICATION_ATTESTATION_OF_COMPUTE => {
            validate_attestation_of_compute_canary(model, errors)
        }
        _ => {}
    }
    validate_modality_calibration_fingerprints(model, errors);
    validate_modality_resource_profiles(model, errors);
}

fn validate_modality_resource_profiles(model: &CatalogModel, errors: &mut Vec<String>) {
    for (artifact, modalities) in &model.modality_assessment.resource_profiles {
        if !model.artifacts.contains_key(artifact) {
            errors.push(format!(
                "{} modality resource profiles reference unknown artifact {}",
                model.model_id, artifact
            ));
        }
        for (modality, profile) in modalities {
            if modality == "text" || !model.adapter.modality_set.contains(modality) {
                errors.push(format!(
                    "{} modality resource profile for {} references unsupported modality {}",
                    model.model_id, artifact, modality
                ));
            }
            let expected_unit = match modality.as_str() {
                "image" => "pixel",
                "audio" => "second",
                "video" => "frame",
                "embedding" => "input_token",
                _ => "",
            };
            if profile.unit != expected_unit {
                errors.push(format!(
                    "{} modality resource profile for {}/{} unit must be {}, got {}",
                    model.model_id, artifact, modality, expected_unit, profile.unit
                ));
            }
            if profile.measurement_source.trim().is_empty() {
                errors.push(format!(
                    "{} modality resource profile for {}/{} requires a memory measurement source",
                    model.model_id, artifact, modality
                ));
            }
            if profile.max_item_bytes == 0
                || profile.max_item_units == 0
                || profile.measured_item_bytes == 0
                || profile.measured_item_units == 0
                || profile.measured_working_set_bytes == 0
                || profile.calibration_baseline_memory_bytes == 0
                || profile.calibration_peak_memory_bytes == 0
                || profile.calibration_f13_budget_bytes == 0
            {
                errors.push(format!(
                    "{} modality resource profile for {}/{} must contain positive measured limits",
                    model.model_id, artifact, modality
                ));
            }
            if profile.measured_item_bytes != profile.max_item_bytes
                || profile.measured_item_units != profile.max_item_units
            {
                errors.push(format!(
                    "{} modality resource profile for {}/{} must be measured at its published maximum item shape",
                    model.model_id, artifact, modality
                ));
            }
            if profile.calibration_peak_memory_bytes < profile.calibration_baseline_memory_bytes
                || profile.calibration_peak_memory_bytes > profile.calibration_f13_budget_bytes
                || profile
                    .calibration_baseline_memory_bytes
                    .saturating_add(profile.measured_working_set_bytes)
                    > profile.calibration_f13_budget_bytes
                || profile.measured_working_set_bytes
                    != modality_profile_working_set_bytes(modality, profile)
            {
                errors.push(format!(
                    "{} modality resource profile for {}/{} must bind its measured working set to peak-minus-baseline or the decoded-item floor within its F13 budget",
                    model.model_id, artifact, modality
                ));
            }
            if !modality_profile_request_bounds_are_valid(profile) {
                errors.push(format!(
                    "{} modality resource profile for {}/{} must use bounded positive request limits with per-request not above in-flight",
                    model.model_id, artifact, modality
                ));
            }
        }
    }
    if model.tier != "launch" {
        return;
    }
    for artifact in model.artifacts.keys() {
        for modality in model
            .adapter
            .modality_set
            .iter()
            .filter(|modality| modality.as_str() != "text")
        {
            if !model
                .modality_assessment
                .resource_profiles
                .get(artifact)
                .is_some_and(|profiles| profiles.contains_key(modality))
            {
                errors.push(format!(
                    "{} modality resource profiles for {} missing served modality {}",
                    model.model_id, artifact, modality
                ));
            }
        }
    }
}

fn modality_profile_working_set_bytes(
    modality: &str,
    profile: &CatalogModalityResourceProfile,
) -> u64 {
    let decoded_floor = match modality {
        "image" => profile.max_item_units.saturating_mul(3).saturating_mul(4),
        "audio" => profile
            .max_item_units
            .saturating_mul(48_000)
            .saturating_mul(4),
        "video" => profile
            .max_item_units
            .saturating_mul(224)
            .saturating_mul(224)
            .saturating_mul(3)
            .saturating_mul(4),
        _ => profile.max_item_bytes,
    }
    .max(profile.max_item_bytes);
    profile
        .calibration_peak_memory_bytes
        .saturating_sub(profile.calibration_baseline_memory_bytes)
        .max(decoded_floor)
        .max(1)
}

fn modality_profile_request_bounds_are_valid(profile: &CatalogModalityResourceProfile) -> bool {
    (1..=MAX_CATALOG_MODALITY_INFLIGHT_ITEMS).contains(&profile.default_max_inflight_items)
        && (1..=MAX_CATALOG_MODALITY_ITEMS_PER_REQUEST)
            .contains(&profile.default_max_items_per_request)
        && profile.default_max_items_per_request <= profile.default_max_inflight_items
}

fn validate_modality_calibration_fingerprints(model: &CatalogModel, errors: &mut Vec<String>) {
    for (artifact, modalities) in &model.modality_assessment.calibrated_fingerprints {
        if !model.artifacts.contains_key(artifact) {
            errors.push(format!(
                "{} modality calibration references unknown artifact {}",
                model.model_id, artifact
            ));
        }
        for (modality, fingerprint) in modalities {
            if !model.adapter.modality_set.contains(modality) {
                errors.push(format!(
                    "{} modality calibration for {} references disabled modality {}",
                    model.model_id, artifact, modality
                ));
            }
            if !is_hex_len(fingerprint, 64) {
                errors.push(format!(
                    "{} modality calibration fingerprint for {}/{} must be 32-byte hex",
                    model.model_id, artifact, modality
                ));
            }
        }
    }
    if model.tier != "launch" {
        return;
    }
    for artifact in model.artifacts.keys() {
        let Some(calibrated) = model
            .modality_assessment
            .calibrated_fingerprints
            .get(artifact)
        else {
            errors.push(format!(
                "{} modality calibration fingerprints missing artifact {}",
                model.model_id, artifact
            ));
            continue;
        };
        for modality in &model.adapter.modality_set {
            if !calibrated.contains_key(modality) {
                errors.push(format!(
                    "{} modality calibration fingerprints for {} missing served modality {}",
                    model.model_id, artifact, modality
                ));
            }
        }
    }
}

fn valid_canary_verification_method(method: &str) -> bool {
    matches!(
        method,
        VERIFICATION_TOKEN_FINGERPRINT
            | VERIFICATION_SEED_PERCEPTUAL_HASH
            | VERIFICATION_EMBEDDING_COSINE
            | VERIFICATION_TRANSCRIPT_MATCH
            | VERIFICATION_AUDIO_FINGERPRINT
            | VERIFICATION_VIDEO_AV_FINGERPRINT
            | VERIFICATION_DECISION_FINGERPRINT
            | VERIFICATION_ATTESTATION_OF_COMPUTE
    )
}

fn canary_verification_method_allowed_for_class(model_class: &str, method: &str) -> bool {
    matches!(
        (model_class, method),
        (DEFAULT_MODEL_CLASS, VERIFICATION_TOKEN_FINGERPRINT)
            | (MODEL_CLASS_EMBEDDING, VERIFICATION_EMBEDDING_COSINE)
            | (
                MODEL_CLASS_IMAGE_GENERATION,
                VERIFICATION_SEED_PERCEPTUAL_HASH
            )
            | (
                MODEL_CLASS_VIDEO_GENERATION,
                VERIFICATION_VIDEO_AV_FINGERPRINT
            )
            | (MODEL_CLASS_STT, VERIFICATION_TRANSCRIPT_MATCH)
            | (
                MODEL_CLASS_TTS | MODEL_CLASS_AUDIO_GENERATION | MODEL_CLASS_MUSIC_GENERATION,
                VERIFICATION_AUDIO_FINGERPRINT
            )
            | (
                MODEL_CLASS_WORKFLOW,
                VERIFICATION_SEED_PERCEPTUAL_HASH
                    | VERIFICATION_AUDIO_FINGERPRINT
                    | VERIFICATION_VIDEO_AV_FINGERPRINT
            )
            | (MODEL_CLASS_DECISION, VERIFICATION_DECISION_FINGERPRINT)
            | (_, VERIFICATION_ATTESTATION_OF_COMPUTE)
    )
}

fn required_launch_output_canary_method(model_class: &str) -> Option<&'static str> {
    match model_class {
        DEFAULT_MODEL_CLASS => Some(VERIFICATION_TOKEN_FINGERPRINT),
        MODEL_CLASS_EMBEDDING => Some(VERIFICATION_EMBEDDING_COSINE),
        MODEL_CLASS_IMAGE_GENERATION => Some(VERIFICATION_SEED_PERCEPTUAL_HASH),
        MODEL_CLASS_VIDEO_GENERATION => Some(VERIFICATION_VIDEO_AV_FINGERPRINT),
        MODEL_CLASS_STT => Some(VERIFICATION_TRANSCRIPT_MATCH),
        MODEL_CLASS_TTS | MODEL_CLASS_AUDIO_GENERATION | MODEL_CLASS_MUSIC_GENERATION => {
            Some(VERIFICATION_AUDIO_FINGERPRINT)
        }
        MODEL_CLASS_DECISION => Some(VERIFICATION_DECISION_FINGERPRINT),
        _ => None,
    }
}

fn validate_decision_fingerprint_canary(model: &CatalogModel, errors: &mut Vec<String>) {
    if model.canary.verification_tolerance_bps.is_some() {
        errors.push(format!(
            "{} decision_fingerprint canary must not set verification_tolerance_bps",
            model.model_id
        ));
    }
    if !model.canary.fingerprints.is_empty()
        || !model.canary.token_prefixes.is_empty()
        || !model.canary.perceptual_hashes.is_empty()
        || !model.canary.embedding_vectors.is_empty()
        || !model.canary.transcripts.is_empty()
        || !model.canary.audio_fingerprints.is_empty()
        || !model.canary.video_fingerprints.is_empty()
    {
        errors.push(format!(
            "{} decision_fingerprint canary must use decision_fingerprints only",
            model.model_id
        ));
    }
    validate_prompt_map_complete(
        model,
        "decision_fingerprints",
        &model.canary.decision_fingerprints,
        errors,
        |model_id, artifact, prompt_id, fingerprint, errors| {
            if prompt_id.trim().is_empty() || !is_lower_hex_len(fingerprint, 64) {
                errors.push(format!(
                    "{model_id} canary decision_fingerprints for {artifact} prompt {prompt_id} must be exact lowercase 32-byte hex"
                ));
            }
        },
    );
}

fn validate_token_fingerprint_canary(model: &CatalogModel, errors: &mut Vec<String>) {
    if model.canary.verification_tolerance_bps.unwrap_or(0) != 0 {
        errors.push(format!(
            "{} token_fingerprint canary must not set verification_tolerance_bps",
            model.model_id
        ));
    }
    if !model.canary.perceptual_hashes.is_empty() {
        errors.push(format!(
            "{} token_fingerprint canary must not set perceptual_hashes",
            model.model_id
        ));
    }
    validate_no_non_text_canary_blobs(model, "token_fingerprint", errors);
    for artifact_name in model.artifacts.keys() {
        if !model.canary.fingerprints.contains_key(artifact_name) {
            errors.push(format!(
                "{} canary fingerprints missing artifact {}",
                model.model_id, artifact_name
            ));
        }
    }
    for (artifact, fingerprint) in &model.canary.fingerprints {
        if !model.artifacts.contains_key(artifact) {
            errors.push(format!(
                "{} canary fingerprint references unknown artifact {}",
                model.model_id, artifact
            ));
        }
        if !is_hex_len(fingerprint, 64) {
            errors.push(format!(
                "{} canary fingerprint for {} must be 32-byte hex",
                model.model_id, artifact
            ));
        }
    }
    validate_token_prefixes(model, errors);
}

fn validate_token_prefixes(model: &CatalogModel, errors: &mut Vec<String>) {
    for (artifact, prefixes) in &model.canary.token_prefixes {
        if !model.artifacts.contains_key(artifact) {
            errors.push(format!(
                "{} canary token_prefixes references unknown artifact {}",
                model.model_id, artifact
            ));
        }
        if prefixes.is_empty() {
            errors.push(format!(
                "{} canary token_prefixes for {} must not be empty",
                model.model_id, artifact
            ));
        }
        for (prompt_id, tokens) in prefixes {
            if prompt_id.trim().is_empty() {
                errors.push(format!(
                    "{} canary token_prefixes for {} has empty prompt id",
                    model.model_id, artifact
                ));
            }
            if tokens.is_empty() {
                errors.push(format!(
                    "{} canary token_prefixes for {} prompt {} must not be empty",
                    model.model_id, artifact, prompt_id
                ));
            }
        }
        let stable_tokens = prefixes.values().map(Vec::len).sum::<usize>();
        if model.tier == "launch" && stable_tokens < MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS {
            errors.push(format!(
                "{} canary token_prefixes for {} contain only {} stable tokens; launch requires at least {}",
                model.model_id,
                artifact,
                stable_tokens,
                MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS
            ));
        }
    }
}

fn validate_seed_perceptual_hash_canary(model: &CatalogModel, errors: &mut Vec<String>) {
    if model.canary.verification_tolerance_bps.is_none() {
        errors.push(format!(
            "{} seed_perceptual_hash canary requires verification_tolerance_bps",
            model.model_id
        ));
    }
    if !model.canary.fingerprints.is_empty() {
        errors.push(format!(
            "{} seed_perceptual_hash canary must use perceptual_hashes, not fingerprints",
            model.model_id
        ));
    }
    if !model.canary.token_prefixes.is_empty() {
        errors.push(format!(
            "{} seed_perceptual_hash canary must not set token_prefixes",
            model.model_id
        ));
    }
    validate_no_non_text_canary_blobs(model, "seed_perceptual_hash", errors);
    for artifact_name in model.artifacts.keys() {
        if !model.canary.perceptual_hashes.contains_key(artifact_name) {
            errors.push(format!(
                "{} canary perceptual_hashes missing artifact {}",
                model.model_id, artifact_name
            ));
        }
    }
    for (artifact, hashes) in &model.canary.perceptual_hashes {
        if !model.artifacts.contains_key(artifact) {
            errors.push(format!(
                "{} canary perceptual_hashes references unknown artifact {}",
                model.model_id, artifact
            ));
        }
        if hashes.is_empty() {
            errors.push(format!(
                "{} canary perceptual_hashes for {} must not be empty",
                model.model_id, artifact
            ));
        }
        for (prompt_id, hash) in hashes {
            if prompt_id.trim().is_empty() {
                errors.push(format!(
                    "{} canary perceptual_hashes for {} has empty prompt id",
                    model.model_id, artifact
                ));
            }
            if !valid_perceptual_hash(hash) {
                errors.push(format!(
                    "{} canary perceptual_hashes for {} prompt {} must be hex between 64 and 256 bits",
                    model.model_id, artifact, prompt_id
                ));
            }
        }
    }
}

fn validate_embedding_cosine_canary(model: &CatalogModel, errors: &mut Vec<String>) {
    validate_text_and_image_blobs_absent(model, "embedding_cosine", errors);
    if !model.canary.transcripts.is_empty()
        || !model.canary.audio_fingerprints.is_empty()
        || !model.canary.video_fingerprints.is_empty()
    {
        errors.push(format!(
            "{} embedding_cosine canary must use embedding_vectors only",
            model.model_id
        ));
    }
    validate_prompt_map_complete(
        model,
        "embedding_vectors",
        &model.canary.embedding_vectors,
        errors,
        |model_id, artifact, prompt_id, vector, errors| {
            if prompt_id.trim().is_empty() {
                errors.push(format!(
                    "{model_id} canary embedding_vectors for {artifact} has empty prompt id"
                ));
            }
            if vector.is_empty() || vector.iter().any(|value| !value.is_finite()) {
                errors.push(format!(
                    "{model_id} canary embedding_vectors for {artifact} prompt {prompt_id} must contain finite values"
                ));
            }
        },
    );
}

fn validate_transcript_match_canary(model: &CatalogModel, errors: &mut Vec<String>) {
    if model.canary.verification_tolerance_bps.is_some() {
        errors.push(format!(
            "{} transcript_match canary must not set verification_tolerance_bps",
            model.model_id
        ));
    }
    validate_text_and_image_blobs_absent(model, "transcript_match", errors);
    if !model.canary.embedding_vectors.is_empty()
        || !model.canary.audio_fingerprints.is_empty()
        || !model.canary.video_fingerprints.is_empty()
    {
        errors.push(format!(
            "{} transcript_match canary must use transcripts only",
            model.model_id
        ));
    }
    validate_prompt_map_complete(
        model,
        "transcripts",
        &model.canary.transcripts,
        errors,
        |model_id, artifact, prompt_id, transcript, errors| {
            if prompt_id.trim().is_empty() {
                errors.push(format!(
                    "{model_id} canary transcripts for {artifact} has empty prompt id"
                ));
            }
            if transcript.trim().is_empty() {
                errors.push(format!(
                    "{model_id} canary transcripts for {artifact} prompt {prompt_id} must not be empty"
                ));
            }
        },
    );
}

fn validate_audio_fingerprint_canary(model: &CatalogModel, errors: &mut Vec<String>) {
    match model.canary.verification_tolerance_bps {
        Some(0..=2_500) => {}
        Some(_) => errors.push(format!(
            "{} audio_fingerprint canary verification_tolerance_bps must be between 0 and 2500",
            model.model_id
        )),
        None => errors.push(format!(
            "{} audio_fingerprint canary requires verification_tolerance_bps",
            model.model_id
        )),
    }
    validate_text_and_image_blobs_absent(model, "audio_fingerprint", errors);
    if !model.canary.embedding_vectors.is_empty()
        || !model.canary.transcripts.is_empty()
        || !model.canary.video_fingerprints.is_empty()
    {
        errors.push(format!(
            "{} audio_fingerprint canary must use audio_fingerprints only",
            model.model_id
        ));
    }
    validate_prompt_map_complete(
        model,
        "audio_fingerprints",
        &model.canary.audio_fingerprints,
        errors,
        |model_id, artifact, prompt_id, fingerprint, errors| {
            if prompt_id.trim().is_empty() {
                errors.push(format!(
                    "{model_id} canary audio_fingerprints for {artifact} has empty prompt id"
                ));
            }
            if !mayhem_gateway::valid_audio_fingerprint(fingerprint) {
                errors.push(format!(
                    "{model_id} canary audio_fingerprints for {artifact} prompt {prompt_id} must be a valid audiospec-v1 spectral fingerprint"
                ));
            }
        },
    );
}

fn validate_video_av_fingerprint_canary(model: &CatalogModel, errors: &mut Vec<String>) {
    match model.canary.verification_tolerance_bps {
        Some(0..=2_500) => {}
        Some(_) => errors.push(format!(
            "{} video_av_fingerprint canary verification_tolerance_bps must be between 0 and 2500",
            model.model_id
        )),
        None => errors.push(format!(
            "{} video_av_fingerprint canary requires verification_tolerance_bps",
            model.model_id
        )),
    }
    validate_text_and_image_blobs_absent(model, "video_av_fingerprint", errors);
    if !model.canary.embedding_vectors.is_empty()
        || !model.canary.transcripts.is_empty()
        || !model.canary.audio_fingerprints.is_empty()
    {
        errors.push(format!(
            "{} video_av_fingerprint canary must use video_fingerprints only",
            model.model_id
        ));
    }
    validate_prompt_map_complete(
        model,
        "video_fingerprints",
        &model.canary.video_fingerprints,
        errors,
        |model_id, artifact, prompt_id, fingerprint, errors| {
            if prompt_id.trim().is_empty() {
                errors.push(format!(
                    "{model_id} canary video_fingerprints for {artifact} has empty prompt id"
                ));
            }
            if !mayhem_gateway::valid_video_av_fingerprint(fingerprint) {
                errors.push(format!(
                    "{model_id} canary video_fingerprints for {artifact} prompt {prompt_id} must be a valid videoav-v1 decoded A/V fingerprint"
                ));
            }
        },
    );
}

fn validate_attestation_of_compute_canary(model: &CatalogModel, errors: &mut Vec<String>) {
    if model.canary.verification_tolerance_bps.is_some() {
        errors.push(format!(
            "{} attestation_of_compute canary must not set verification_tolerance_bps",
            model.model_id
        ));
    }
    if !model.canary.fingerprints.is_empty()
        || !model.canary.token_prefixes.is_empty()
        || !model.canary.perceptual_hashes.is_empty()
        || !model.canary.embedding_vectors.is_empty()
        || !model.canary.transcripts.is_empty()
        || !model.canary.audio_fingerprints.is_empty()
        || !model.canary.video_fingerprints.is_empty()
    {
        errors.push(format!(
            "{} attestation_of_compute canary must not carry output calibration blobs",
            model.model_id
        ));
    }
}

fn validate_text_and_image_blobs_absent(
    model: &CatalogModel,
    method: &str,
    errors: &mut Vec<String>,
) {
    if !model.canary.fingerprints.is_empty()
        || !model.canary.token_prefixes.is_empty()
        || !model.canary.perceptual_hashes.is_empty()
    {
        errors.push(format!(
            "{} {method} canary must not set fingerprints, token_prefixes, or perceptual_hashes",
            model.model_id
        ));
    }
}

fn validate_no_non_text_canary_blobs(model: &CatalogModel, method: &str, errors: &mut Vec<String>) {
    if !model.canary.embedding_vectors.is_empty()
        || !model.canary.transcripts.is_empty()
        || !model.canary.audio_fingerprints.is_empty()
        || !model.canary.video_fingerprints.is_empty()
    {
        errors.push(format!(
            "{} {method} canary must not set embedding_vectors, transcripts, audio_fingerprints, or video_fingerprints",
            model.model_id
        ));
    }
}

fn validate_prompt_map_complete<T>(
    model: &CatalogModel,
    field: &str,
    map: &BTreeMap<String, BTreeMap<String, T>>,
    errors: &mut Vec<String>,
    validate_value: impl Fn(&str, &str, &str, &T, &mut Vec<String>),
) {
    for artifact_name in model.artifacts.keys() {
        if !map.contains_key(artifact_name) {
            errors.push(format!(
                "{} canary {field} missing artifact {}",
                model.model_id, artifact_name
            ));
        }
    }
    for (artifact, prompts) in map {
        if !model.artifacts.contains_key(artifact) {
            errors.push(format!(
                "{} canary {field} references unknown artifact {}",
                model.model_id, artifact
            ));
        }
        if prompts.is_empty() {
            errors.push(format!(
                "{} canary {field} for {} must not be empty",
                model.model_id, artifact
            ));
        }
        for (prompt_id, value) in prompts {
            validate_value(&model.model_id, artifact, prompt_id, value, errors);
        }
    }
}

fn valid_perceptual_hash(value: &str) -> bool {
    let bits = value.len().saturating_mul(4);
    (64..=256).contains(&bits) && value.as_bytes().iter().all(u8::is_ascii_hexdigit)
}

fn valid_model_class(model_class: &str) -> bool {
    matches!(
        model_class,
        DEFAULT_MODEL_CLASS
            | MODEL_CLASS_EMBEDDING
            | MODEL_CLASS_IMAGE_GENERATION
            | MODEL_CLASS_VIDEO_GENERATION
            | MODEL_CLASS_TTS
            | MODEL_CLASS_STT
            | MODEL_CLASS_AUDIO_GENERATION
            | MODEL_CLASS_MUSIC_GENERATION
            | MODEL_CLASS_WORKFLOW
            | MODEL_CLASS_DECISION
    )
}

fn valid_output_modality(modality: &str) -> bool {
    matches!(modality, "text" | "embedding" | "image" | "video" | "audio")
}

fn output_modality_allowed_for_class(model_class: &str, modality: &str) -> bool {
    matches!(
        (model_class, modality),
        (DEFAULT_MODEL_CLASS, "text")
            | (MODEL_CLASS_EMBEDDING, "embedding")
            | (MODEL_CLASS_IMAGE_GENERATION, "image")
            | (MODEL_CLASS_VIDEO_GENERATION, "video" | "audio")
            | (
                MODEL_CLASS_TTS | MODEL_CLASS_AUDIO_GENERATION | MODEL_CLASS_MUSIC_GENERATION,
                "audio"
            )
            | (MODEL_CLASS_STT, "text")
            | (MODEL_CLASS_WORKFLOW, "image" | "video" | "audio")
            | (MODEL_CLASS_DECISION, "text")
    )
}

fn validate_model_caps_modalities(model: &CatalogModel, errors: &mut Vec<String>) {
    if let Some(modality) = model.caps.output_modality.as_deref() {
        if !valid_output_modality(modality) {
            errors.push(format!(
                "{} caps.output_modality is unsupported: {}",
                model.model_id, modality
            ));
        } else if !output_modality_allowed_for_class(&model.model_class, modality) {
            errors.push(format!(
                "{} caps.output_modality {} is not allowed for model_class {}",
                model.model_id, modality, model.model_class
            ));
        }
    }
    let mut seen = BTreeSet::new();
    for modality in &model.caps.output_modalities {
        if !valid_output_modality(modality) {
            errors.push(format!(
                "{} caps.output_modalities entry is unsupported: {}",
                model.model_id, modality
            ));
        } else if !output_modality_allowed_for_class(&model.model_class, modality) {
            errors.push(format!(
                "{} caps.output_modalities entry {} is not allowed for model_class {}",
                model.model_id, modality, model.model_class
            ));
        }
        if !seen.insert(modality.clone()) {
            errors.push(format!(
                "{} caps.output_modalities duplicates {}",
                model.model_id, modality
            ));
        }
    }
    if let Some(modality) = model.caps.output_modality.as_deref() {
        if !model.caps.output_modalities.is_empty()
            && !model
                .caps
                .output_modalities
                .iter()
                .any(|entry| entry == modality)
        {
            errors.push(format!(
                "{} caps.output_modalities must include output_modality {}",
                model.model_id, modality
            ));
        }
    }
    for (flag, modality) in [("image", "image"), ("video", "video")] {
        let enabled = match flag {
            "image" => model.caps.image,
            "video" => model.caps.video,
            _ => false,
        };
        if enabled && !output_modality_allowed_for_class(&model.model_class, modality) {
            errors.push(format!(
                "{} caps.{} output is not allowed for model_class {}",
                model.model_id, flag, model.model_class
            ));
        }
    }
}

fn validate_model_adapter(model: &CatalogModel, errors: &mut Vec<String>) {
    let adapter = &model.adapter;
    validate_endpoint_families(model, errors);
    if !matches!(
        adapter.chat_template_id.as_str(),
        "generic_chatml"
            | "llama3-instruct"
            | "qwen2.5-instruct"
            | "qwen3.5-instruct"
            | mayhem_proto::CHAT_TEMPLATE_QWEN4
            | crate::managed_openai_compatible::deepseek::CHAT_TEMPLATE
            | "smolvlm2-instruct"
            | "gemma4-instruct"
    ) {
        errors.push(format!(
            "{} adapter.chat_template_id is unsupported: {}",
            model.model_id, adapter.chat_template_id
        ));
    }
    if adapter.chat_template_id == crate::managed_openai_compatible::deepseek::CHAT_TEMPLATE
        && (!mayhem_proto::is_native_deepseek_v41(&model.model_id)
            || model.artifacts.values().any(|artifact| artifact.engine != "openai-compatible"))
    {
        errors.push(format!("{} DeepSeek rendering requires its signed native runtime", model.model_id));
    }
    if adapter.chat_template_id == mayhem_proto::CHAT_TEMPLATE_QWEN4
        && model
            .artifacts
            .values()
            .any(|artifact| artifact.engine != "openai-compatible")
    {
        errors.push(format!(
            "{} native Qwen4 needs an openai-compatible runtime",
            model.model_id
        ));
    }
    if !matches!(
        adapter.tool_call_strategy.as_str(),
        "none" | "mayhem_json" | "openai_tool_calls" | "qwen_function_xml" | "gemma_function_call"
    ) {
        errors.push(format!(
            "{} adapter.tool_call_strategy is unsupported: {}",
            model.model_id, adapter.tool_call_strategy
        ));
    }
    if !matches!(adapter.reasoning_passthrough.as_str(), "strip" | "preserve") {
        errors.push(format!(
            "{} adapter.reasoning_passthrough is unsupported: {}",
            model.model_id, adapter.reasoning_passthrough
        ));
    }
    if adapter.modality_set.is_empty() || adapter.modality_set.len() > 8 {
        errors.push(format!(
            "{} adapter.modality_set must have 1..=8 entries",
            model.model_id
        ));
    }
    let mut seen = BTreeSet::new();
    for modality in &adapter.modality_set {
        if !valid_adapter_modality(modality) {
            errors.push(format!(
                "{} adapter.modality_set entry is unsupported: {}",
                model.model_id, modality
            ));
        } else if !adapter_modality_allowed(model, modality) {
            errors.push(format!(
                "{} adapter.modality_set entry {} is not allowed by model caps",
                model.model_id, modality
            ));
        }
        if !seen.insert(modality.clone()) {
            errors.push(format!(
                "{} adapter.modality_set duplicates {}",
                model.model_id, modality
            ));
        }
    }
}

fn validate_model_specialities(model: &CatalogModel, errors: &mut Vec<String>) {
    let assessment = &model.speciality_assessment;
    if assessment.evidence.is_empty()
        || assessment
            .evidence
            .iter()
            .any(|entry| entry.trim().is_empty())
    {
        errors.push(format!(
            "{} speciality_assessment.evidence must record the pinned card/config research even when no speciality is detected",
            model.model_id
        ));
    }

    let mut detected = BTreeSet::new();
    for name in &assessment.detected {
        if !valid_endpoint_attribute_name(name) || !detected.insert(name.as_str()) {
            errors.push(format!(
                "{} speciality_assessment.detected contains an invalid or duplicate speciality {}",
                model.model_id, name
            ));
        }
    }

    let mut descriptors = BTreeMap::new();
    for descriptor in &model.adapter.specialities {
        validate_speciality_descriptor(model, descriptor, errors);
        if descriptors
            .insert(descriptor.name.as_str(), descriptor)
            .is_some()
        {
            errors.push(format!(
                "{} adapter.specialities duplicates {}",
                model.model_id, descriptor.name
            ));
        }
        if !detected.contains(descriptor.name.as_str()) {
            errors.push(format!(
                "{} adapter speciality {} has no detection evidence",
                model.model_id, descriptor.name
            ));
        }
        if assessment.unsupported.contains_key(&descriptor.name) {
            errors.push(format!(
                "{} speciality {} cannot be both adapterized and unsupported",
                model.model_id, descriptor.name
            ));
        }
    }

    for (name, reason) in &assessment.unsupported {
        if !detected.contains(name.as_str()) {
            errors.push(format!(
                "{} unsupported speciality {} was not detected",
                model.model_id, name
            ));
        }
        if reason.trim().is_empty() {
            errors.push(format!(
                "{} unsupported speciality {} requires an explicit artifact/backend reason",
                model.model_id, name
            ));
        }
    }
    for name in &detected {
        if !descriptors.contains_key(name) && !assessment.unsupported.contains_key(*name) {
            errors.push(format!(
                "{} detected speciality {} is neither adapterized nor explicitly unsupported",
                model.model_id, name
            ));
        }
    }

    validate_artifact_speciality_levels(model, &descriptors, errors);

    for contract in &model.adapter.endpoint_families {
        for (name, mapping) in &contract.speciality_mappings {
            let Some(descriptor) = descriptors.get(name.as_str()) else {
                errors.push(format!(
                    "{} endpoint family {} maps unknown speciality {}",
                    model.model_id, contract.family, name
                ));
                continue;
            };
            if !contract.request_attributes.contains(&mapping.request_path) {
                errors.push(format!(
                    "{} endpoint family {} speciality {} maps undeclared request path {}",
                    model.model_id, contract.family, name, mapping.request_path
                ));
                continue;
            }
            if !valid_endpoint_attribute_name(&mapping.native_path) {
                errors.push(format!(
                    "{} endpoint family {} speciality {} has invalid native path {}",
                    model.model_id, contract.family, name, mapping.native_path
                ));
            }
            let Some(spec) = contract.request_attribute_specs.get(&mapping.request_path) else {
                continue;
            };
            let expected_levels = descriptor
                .levels
                .iter()
                .map(|level| Value::String(level.name.clone()))
                .collect::<Vec<_>>();
            let expected_native_values = descriptor
                .levels
                .iter()
                .map(|level| level.native_value.clone())
                .collect::<Vec<_>>();
            let default_native_value = descriptor
                .levels
                .iter()
                .find(|level| level.name == descriptor.default_level)
                .map(|level| &level.native_value);
            let native_qwen4_control = model.adapter.chat_template_id
                == mayhem_proto::CHAT_TEMPLATE_QWEN4
                && mapping.selector == EndpointSpecialitySelector::Exact
                && mapping.target == EndpointSpecialityTarget::ChatTemplateKwarg
                && mapping.request_path == *name
                && mapping.native_path == *name
                && matches!(name.as_str(), "reasoning_effort" | "preserve_thinking");
            let defer_to_descriptor = (native_qwen4_control
                && !contract.required_request_attributes.contains(&mapping.request_path))
                || (name == "reasoning_effort"
                    && mayhem_proto::deepseek_thinking_contract(contract));
            let has_alternate_effort = native_qwen4_control
                && name == "reasoning_effort"
                && ["enable_thinking", "reasoning.effort"].iter().any(|path| {
                    contract
                        .request_attributes
                        .iter()
                        .any(|attribute| attribute == path)
                });
            let reasoning_object_sets_effort = contract
                .request_attribute_specs
                .get("reasoning")
                .and_then(|spec| spec.default.as_ref())
                .is_some_and(|default| default.get("effort").is_some());
            if has_alternate_effort
                && (reasoning_object_sets_effort
                    || ["reasoning_effort", "enable_thinking", "reasoning.effort"]
                        .iter()
                        .any(|path| {
                            contract
                                .required_request_attributes
                                .iter()
                                .any(|attribute| attribute == path)
                                || contract
                                    .request_attribute_specs
                                    .get(*path)
                                    .is_some_and(|spec| spec.default.is_some())
                        }))
            {
                errors.push(format!(
                    "{} endpoint family {} must keep native Qwen4 effort controls optional without request defaults when alternate controls are declared",
                    model.model_id, contract.family
                ));
            }
            // Alternate native controls must be resolved before the descriptor supplies a default.
            let request_default_matches = |expected: Option<&Value>| {
                (defer_to_descriptor && spec.default.is_none()) || spec.default.as_ref() == expected
            };
            let complete_boolean_domain = defer_to_descriptor
                && name == "preserve_thinking"
                && descriptor.mechanism == "boolean"
                && spec.value_types == [EndpointValueType::Boolean]
                && spec.enum_values.is_empty()
                && expected_native_values.len() == 2
                && expected_native_values.contains(&Value::Bool(false))
                && expected_native_values.contains(&Value::Bool(true));
            let level_name_contract = spec.value_types == [EndpointValueType::String]
                && spec.enum_values == expected_levels
                && request_default_matches(Some(&Value::String(descriptor.default_level.clone())))
                && expected_levels
                    .iter()
                    .all(|level| spec.calibration_values.contains(level));
            let native_value_contract = (spec.enum_values == expected_native_values
                || complete_boolean_domain)
                && request_default_matches(default_native_value)
                && expected_native_values
                    .iter()
                    .all(|value| spec.calibration_values.contains(value));
            match mapping.selector {
                EndpointSpecialitySelector::Exact => {
                    if !level_name_contract && !native_value_contract {
                        errors.push(format!(
                            "{} endpoint family {} speciality {} request spec must expose exactly its signed level names or native values, default, and calibration values",
                            model.model_id, contract.family, name
                        ));
                    }
                }
                EndpointSpecialitySelector::NonEmpty => {
                    let native_bools = descriptor
                        .levels
                        .iter()
                        .filter_map(|level| level.native_value.as_bool())
                        .collect::<BTreeSet<_>>();
                    if descriptor.levels.len() != 2
                        || native_bools != BTreeSet::from([false, true])
                        || default_native_value.and_then(Value::as_bool) != Some(false)
                    {
                        errors.push(format!(
                            "{} endpoint family {} speciality {} non_empty selector requires exactly false/true native levels with false as the default",
                            model.model_id, contract.family, name
                        ));
                    }
                    if spec.default.as_ref().is_some_and(|default| {
                        mayhem_proto::endpoint_speciality_effective_native_value(
                            mapping,
                            Some(default),
                        ) != Some(Value::Bool(false))
                    }) {
                        errors.push(format!(
                            "{} endpoint family {} speciality {} non_empty selector default must be absent or empty",
                            model.model_id, contract.family, name
                        ));
                    }
                }
            }
            if mapping.target == EndpointSpecialityTarget::PromptSuffix
                && descriptor
                    .levels
                    .iter()
                    .any(|level| !level.native_value.is_string())
            {
                errors.push(format!(
                    "{} endpoint family {} prompt-suffix speciality {} requires string native values",
                    model.model_id, contract.family, name
                ));
            }
        }
        for descriptor in descriptors.values() {
            if !contract.speciality_mappings.contains_key(&descriptor.name) {
                errors.push(format!(
                    "{} endpoint family {} is missing native mapping for speciality {}",
                    model.model_id, contract.family, descriptor.name
                ));
            }
        }
    }

    validate_speciality_calibrations(model, &descriptors, errors);
}

fn validate_artifact_speciality_levels(
    model: &CatalogModel,
    descriptors: &BTreeMap<&str, &ModelSpecialityDescriptor>,
    errors: &mut Vec<String>,
) {
    for (artifact_name, artifact) in &model.artifacts {
        let effective = artifact_effective_speciality_levels(model, artifact);
        for name in effective.keys() {
            if !descriptors.contains_key(name.as_str()) {
                errors.push(format!(
                    "{} artifact {} speciality_levels references unknown speciality {}",
                    model.model_id, artifact_name, name
                ));
            }
        }
        for descriptor in descriptors.values() {
            let Some(levels) = effective.get(&descriptor.name) else {
                errors.push(format!(
                    "{} artifact {} speciality_levels omits speciality {}",
                    model.model_id, artifact_name, descriptor.name
                ));
                continue;
            };
            if levels.is_empty() || levels.len() > 16 {
                errors.push(format!(
                    "{} artifact {} speciality {} must support 1..=16 levels",
                    model.model_id, artifact_name, descriptor.name
                ));
                continue;
            }
            let mut unique = BTreeSet::new();
            for level in levels {
                if !unique.insert(level.as_str()) {
                    errors.push(format!(
                        "{} artifact {} speciality {} duplicates level {}",
                        model.model_id, artifact_name, descriptor.name, level
                    ));
                } else if !descriptor
                    .levels
                    .iter()
                    .any(|declared| declared.name == *level)
                {
                    errors.push(format!(
                        "{} artifact {} speciality {} references unknown level {}",
                        model.model_id, artifact_name, descriptor.name, level
                    ));
                }
            }
            if !unique.contains(descriptor.default_level.as_str()) {
                errors.push(format!(
                    "{} artifact {} speciality {} must include default level {}",
                    model.model_id, artifact_name, descriptor.name, descriptor.default_level
                ));
            }
        }
    }
}

fn validate_speciality_descriptor(
    model: &CatalogModel,
    descriptor: &ModelSpecialityDescriptor,
    errors: &mut Vec<String>,
) {
    let label = format!("{} speciality {}", model.model_id, descriptor.name);
    if !valid_endpoint_attribute_name(&descriptor.name) {
        errors.push(format!("{label} has an invalid normalized name"));
    }
    if !matches!(
        descriptor.mechanism.as_str(),
        "enum" | "token_budget" | "boolean" | "string_enum"
    ) {
        errors.push(format!(
            "{label} mechanism must be enum, token_budget, boolean, or string_enum"
        ));
    }
    if descriptor.levels.len() < 2 || descriptor.levels.len() > 16 {
        errors.push(format!("{label} must declare 2..=16 researched levels"));
    }
    if descriptor.research_evidence.is_empty()
        || descriptor
            .research_evidence
            .iter()
            .any(|entry| entry.trim().is_empty())
    {
        errors.push(format!("{label} requires non-empty live research evidence"));
    }
    let mut calibration_modalities = BTreeSet::new();
    for modality in &descriptor.calibration_modalities {
        if modality == "text" {
            errors.push(format!(
                "{label} calibration_modalities uses an empty list for text-only calibration"
            ));
        } else if !valid_adapter_modality(modality)
            || !model.adapter.modality_set.contains(modality)
        {
            errors.push(format!(
                "{label} calibration modality {modality} is not served by the model adapter"
            ));
        }
        if !calibration_modalities.insert(modality.as_str()) {
            errors.push(format!(
                "{label} duplicates calibration modality {modality}"
            ));
        }
    }
    let mut names = BTreeSet::new();
    let mut ranks = BTreeSet::new();
    for level in &descriptor.levels {
        if !valid_endpoint_attribute_name(&level.name) || !names.insert(level.name.as_str()) {
            errors.push(format!(
                "{label} contains invalid or duplicate level {}",
                level.name
            ));
        }
        if !ranks.insert(level.rank) {
            errors.push(format!("{label} duplicates level rank {}", level.rank));
        }
        let native_type_ok = match descriptor.mechanism.as_str() {
            "boolean" => level.native_value.is_boolean(),
            "token_budget" => level.native_value.as_u64().is_some(),
            "enum" | "string_enum" => level.native_value.is_string(),
            _ => false,
        };
        if !native_type_ok {
            errors.push(format!(
                "{label} level {} native value does not match mechanism {}",
                level.name, descriptor.mechanism
            ));
        }
        if descriptor.name == "reasoning_effort"
            && level.default_max_output_tokens.unwrap_or_default() == 0
        {
            errors.push(format!(
                "{label} level {} requires a positive default output-token cap",
                level.name
            ));
        }
        if level.max_reasoning_tokens.is_some_and(|reasoning| {
            level
                .default_max_output_tokens
                .is_none_or(|output| reasoning > output)
        }) {
            errors.push(format!(
                "{label} level {} max_reasoning_tokens must fit its default output cap",
                level.name
            ));
        }
    }
    if !names.contains(descriptor.default_level.as_str()) {
        errors.push(format!(
            "{label} default level {} is not declared",
            descriptor.default_level
        ));
    }
}

fn validate_speciality_calibrations(
    model: &CatalogModel,
    descriptors: &BTreeMap<&str, &ModelSpecialityDescriptor>,
    errors: &mut Vec<String>,
) {
    for (artifact, specialities) in &model.speciality_assessment.calibrated {
        let Some(catalog_artifact) = model.artifacts.get(artifact) else {
            errors.push(format!(
                "{} speciality calibration references unknown artifact {}",
                model.model_id, artifact
            ));
            continue;
        };
        let effective = artifact_effective_speciality_levels(model, catalog_artifact);
        for (name, levels) in specialities {
            let Some(descriptor) = descriptors.get(name.as_str()) else {
                errors.push(format!(
                    "{} speciality calibration for {} references unknown speciality {}",
                    model.model_id, artifact, name
                ));
                continue;
            };
            let supported = effective.get(name);
            if supported.is_none() {
                errors.push(format!(
                    "{} speciality calibration for {} contains unsupported speciality {}",
                    model.model_id, artifact, name
                ));
            }
            for (level_name, calibration) in levels {
                if !descriptor
                    .levels
                    .iter()
                    .any(|level| level.name == *level_name)
                {
                    errors.push(format!(
                        "{} speciality calibration for {}/{}/{} references an unknown level",
                        model.model_id, artifact, name, level_name
                    ));
                } else if supported.is_none_or(|levels| !levels.contains(level_name)) {
                    errors.push(format!(
                        "{} speciality calibration for {}/{}/{} is not supported by that artifact",
                        model.model_id, artifact, name, level_name
                    ));
                }
                let stable_tokens = calibration
                    .token_prefixes
                    .values()
                    .map(Vec::len)
                    .sum::<usize>();
                let verification_method = calibration
                    .verification_method
                    .as_deref()
                    .unwrap_or("token_fingerprint");
                let valid = if verification_method == "token_fingerprint" {
                    !calibration.token_prefixes.is_empty()
                        && calibration
                            .token_prefixes
                            .values()
                            .all(|tokens| !tokens.is_empty())
                        && calibration.output_tokens_min > 0
                        && calibration.output_tokens_max >= calibration.output_tokens_min
                        && calibration.reasoning_tokens_max >= calibration.reasoning_tokens_min
                        && calibration.reasoning_tokens_max <= calibration.output_tokens_max
                        && (model.tier != "launch"
                            || stable_tokens >= MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS)
                } else {
                    verification_method == model.canary.verification_method
                        && matches!(
                            verification_method,
                            "seed_perceptual_hash"
                                | "embedding_cosine"
                                | "transcript_match"
                                | "audio_fingerprint"
                                | "video_av_fingerprint"
                        )
                        && calibration.token_prefixes.is_empty()
                        && calibration.output_tokens_min == 0
                        && calibration.output_tokens_max == 0
                        && calibration.reasoning_tokens_min == 0
                        && calibration.reasoning_tokens_max == 0
                };
                if !is_hex_len(&calibration.fingerprint, 64) || !valid {
                    errors.push(format!(
                        "{} speciality calibration for {}/{}/{} is invalid for verification method {}",
                        model.model_id, artifact, name, level_name, verification_method
                    ));
                }
            }
        }
    }
    for (artifact_name, artifact) in &model.artifacts {
        let effective = artifact_effective_speciality_levels(model, artifact);
        let calibrated_specialities = model.speciality_assessment.calibrated.get(artifact_name);
        for descriptor in descriptors.values() {
            let supported = effective.get(&descriptor.name);
            let calibrated =
                calibrated_specialities.and_then(|specialities| specialities.get(&descriptor.name));
            if let Some(supported) = supported {
                for level in supported {
                    if !calibrated.is_some_and(|levels| levels.contains_key(level)) {
                        errors.push(format!(
                            "{} speciality calibration for {}/{} missing level {}",
                            model.model_id, artifact_name, descriptor.name, level
                        ));
                    }
                }
            }
            if let Some(calibrated) = calibrated {
                for level in calibrated.keys() {
                    if supported.is_none_or(|levels| !levels.contains(level)) {
                        errors.push(format!(
                            "{} speciality calibration for {}/{} has unsupported extra level {}",
                            model.model_id, artifact_name, descriptor.name, level
                        ));
                    }
                }
            }
        }
        if let Some(calibrated_specialities) = calibrated_specialities {
            for name in calibrated_specialities.keys() {
                if !effective.contains_key(name) {
                    errors.push(format!(
                        "{} speciality calibration for {} has unsupported extra speciality {}",
                        model.model_id, artifact_name, name
                    ));
                }
            }
        }
    }
}

fn endpoint_template_for_model(
    model: &CatalogModel,
    family: &str,
) -> Option<EndpointFamilyContract> {
    let mut template = endpoint_contract_template(family)?;
    if mayhem_proto::is_native_deepseek_v41(&model.model_id)
        && model.adapter.chat_template_id == crate::managed_openai_compatible::deepseek::CHAT_TEMPLATE
        && matches!(
            family,
            mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS
                | mayhem_proto::ENDPOINT_OPENAI_COMPLETIONS
                | mayhem_proto::ENDPOINT_OPENAI_RESPONSES
                | mayhem_proto::ENDPOINT_HF_MULTIMODAL_CHAT
        )
    {
        use mayhem_proto::{EndpointAttributeSpec, DEEPSEEK_THINKING_PATHS};
        let mut effort = EndpointAttributeSpec::new(EndpointValueType::Integer);
        effort.minimum = Some(1.0);
        effort.maximum = Some(100.0);
        for (path, spec) in DEEPSEEK_THINKING_PATHS.into_iter().zip([
            EndpointAttributeSpec::new(EndpointValueType::Object),
            EndpointAttributeSpec::new(EndpointValueType::Boolean),
            effort,
        ]) {
            template.request_attributes.push(path.to_owned());
            template.request_attribute_specs.insert(path.to_owned(), spec);
        }
        return Some(template);
    }
    if model.adapter.chat_template_id != mayhem_proto::CHAT_TEMPLATE_QWEN4 {
        return Some(template);
    }
    let paths: &[&str] = match family {
        mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS => &["enable_thinking"],
        mayhem_proto::ENDPOINT_OPENAI_COMPLETIONS | mayhem_proto::ENDPOINT_HF_MULTIMODAL_CHAT => {
            &["repeat_penalty"]
        }
        mayhem_proto::ENDPOINT_OPENAI_RESPONSES => &[
            "enable_thinking",
            "reasoning.effort",
            "repeat_penalty",
            "frequency_penalty",
            "presence_penalty",
            "seed",
            "stop",
        ],
        _ => return Some(template),
    };
    let chat = endpoint_contract_template(mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS)
        .expect("OpenAI Chat template is defined");
    for path in paths {
        let spec = match *path {
            "enable_thinking" => {
                mayhem_proto::EndpointAttributeSpec::new(EndpointValueType::Boolean)
            }
            "reasoning.effort" => {
                let mut spec = mayhem_proto::EndpointAttributeSpec::new(EndpointValueType::String);
                spec.enum_values = ["off", "low", "high", "xhigh"]
                    .into_iter()
                    .map(Value::from)
                    .collect();
                spec
            }
            path => chat.request_attribute_specs[path].clone(),
        };
        template.request_attributes.push((*path).to_owned());
        template
            .request_attribute_specs
            .insert((*path).to_owned(), spec);
    }
    Some(template)
}

fn validate_endpoint_families(model: &CatalogModel, errors: &mut Vec<String>) {
    let contracts = &model.adapter.endpoint_families;
    if contracts.is_empty() || contracts.len() > 12 {
        errors.push(format!(
            "{} adapter.endpoint_families must contain 1..=12 task contracts",
            model.model_id
        ));
    }
    let mut families = BTreeSet::new();
    for contract in contracts {
        if !valid_endpoint_family(&contract.family) {
            errors.push(format!(
                "{} adapter.endpoint_families contains unsupported family {}",
                model.model_id, contract.family
            ));
        } else if !endpoint_family_allowed_for_model(model, &contract.family) {
            errors.push(format!(
                "{} endpoint family {} is not compatible with model_class {} and modalities {:?}",
                model.model_id, contract.family, model.model_class, model.adapter.modality_set
            ));
        } else if let Some(template) = endpoint_template_for_model(model, &contract.family) {
            let speciality_paths = contract
                .speciality_mappings
                .values()
                .map(|mapping| mapping.request_path.as_str())
                .collect::<BTreeSet<_>>();
            for attribute in &contract.request_attributes {
                if !template.request_attributes.contains(attribute)
                    && !speciality_paths.contains(attribute.as_str())
                {
                    errors.push(format!(
                        "{} endpoint family {} declares unknown request attribute {}",
                        model.model_id, contract.family, attribute
                    ));
                }
            }
            for required in &template.required_request_attributes {
                if !contract.required_request_attributes.contains(required) {
                    errors.push(format!(
                        "{} endpoint family {} omits standard required request attribute {}",
                        model.model_id, contract.family, required
                    ));
                }
            }
            for attribute in &contract.response_attributes {
                if !template.response_attributes.contains(attribute) {
                    errors.push(format!(
                        "{} endpoint family {} declares unknown response attribute {}",
                        model.model_id, contract.family, attribute
                    ));
                }
            }
            for required in &template.required_response_attributes {
                if !contract.required_response_attributes.contains(required) {
                    errors.push(format!(
                        "{} endpoint family {} omits standard required response attribute {}",
                        model.model_id, contract.family, required
                    ));
                }
            }
        }
        if !families.insert(contract.family.as_str()) {
            errors.push(format!(
                "{} adapter.endpoint_families duplicates {}",
                model.model_id, contract.family
            ));
        }
        validate_endpoint_attribute_names(
            &model.model_id,
            &contract.family,
            "request_attributes",
            &contract.request_attributes,
            errors,
        );
        validate_endpoint_attribute_names(
            &model.model_id,
            &contract.family,
            "required_response_attributes",
            &contract.required_response_attributes,
            errors,
        );
        validate_endpoint_attribute_names(
            &model.model_id,
            &contract.family,
            "required_request_attributes",
            &contract.required_request_attributes,
            errors,
        );
        validate_endpoint_attribute_names(
            &model.model_id,
            &contract.family,
            "response_attributes",
            &contract.response_attributes,
            errors,
        );
        validate_endpoint_attribute_specs(model, contract, errors);
        validate_reasoning_history_contract(model, contract, errors);
        validate_image_endpoint_defaults(model, contract, errors);
        for required in &contract.required_request_attributes {
            if !contract.request_attributes.contains(required) {
                errors.push(format!(
                    "{} endpoint family {} requires undeclared request attribute {}",
                    model.model_id, contract.family, required
                ));
            }
        }
        for required in &contract.required_response_attributes {
            if !contract.response_attributes.contains(required) {
                errors.push(format!(
                    "{} endpoint family {} requires undeclared response attribute {}",
                    model.model_id, contract.family, required
                ));
            }
        }
    }
    for required in required_endpoint_families(model) {
        if !families.contains(required) {
            errors.push(format!(
                "{} adapter.endpoint_families missing required compatible family {}",
                model.model_id, required
            ));
        }
    }
}

fn validate_reasoning_history_contract(
    model: &CatalogModel,
    contract: &EndpointFamilyContract,
    errors: &mut Vec<String>,
) {
    let requires_message_fields = model
        .min_app_version
        .as_deref()
        .and_then(|value| semver::Version::parse(value.trim()).ok())
        .is_some_and(|version| version >= semver::Version::new(0, 2, 166));
    if !requires_message_fields
        || !matches!(
            contract.family.as_str(),
            mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS
                | mayhem_proto::ENDPOINT_HF_MULTIMODAL_CHAT
        )
        || !contract
            .speciality_mappings
            .contains_key("thinking_history")
    {
        return;
    }

    for path in ["messages.reasoning", "messages.reasoning_content"] {
        if !contract
            .request_attributes
            .iter()
            .any(|attribute| attribute == path)
        {
            errors.push(format!(
                "{} endpoint family {} exposes thinking_history but omits {}",
                model.model_id, contract.family, path
            ));
        }
    }
}

fn validate_image_endpoint_defaults(
    model: &CatalogModel,
    contract: &EndpointFamilyContract,
    errors: &mut Vec<String>,
) {
    let has_default = |path: &str| {
        contract
            .request_attribute_specs
            .get(path)
            .and_then(|spec| spec.default.as_ref())
            .is_some()
    };
    let is_required = |path: &str| {
        contract
            .required_request_attributes
            .iter()
            .any(|required| required == path)
    };
    match contract.family.as_str() {
        mayhem_proto::ENDPOINT_OPENAI_IMAGE_GENERATIONS => {
            let has_size = contract
                .request_attributes
                .iter()
                .any(|path| path == "size");
            let has_width = contract
                .request_attributes
                .iter()
                .any(|path| path == "width");
            let has_height = contract
                .request_attributes
                .iter()
                .any(|path| path == "height");
            if has_width != has_height {
                errors.push(format!(
                    "{} endpoint family {} must declare width and height together",
                    model.model_id, contract.family
                ));
            }
            let width_default = has_default("width");
            let height_default = has_default("height");
            if width_default != height_default {
                errors.push(format!(
                    "{} endpoint family {} must default width and height together",
                    model.model_id, contract.family
                ));
            }
            let size_resolution = has_size && (has_default("size") || is_required("size"));
            let dimension_resolution = has_width
                && has_height
                && ((width_default && height_default)
                    || (is_required("width") && is_required("height")));
            if size_resolution == dimension_resolution {
                errors.push(format!(
                    "{} endpoint family {} must resolve exactly one signed default dimension representation: size or width/height",
                    model.model_id, contract.family
                ));
            }
            for path in ["n", "steps", "cfg_scale", "response_format"] {
                if !contract
                    .request_attributes
                    .iter()
                    .any(|declared| declared == path)
                {
                    errors.push(format!(
                        "{} endpoint family {} must declare {}",
                        model.model_id, contract.family, path
                    ));
                } else if !has_default(path) && !is_required(path) {
                    errors.push(format!(
                        "{} endpoint family {} requires a signed default for {}",
                        model.model_id, contract.family, path
                    ));
                }
            }
        }
        mayhem_proto::ENDPOINT_OPENAI_VIDEOS => {
            let has_width = contract
                .request_attributes
                .iter()
                .any(|path| path == "width");
            let has_height = contract
                .request_attributes
                .iter()
                .any(|path| path == "height");
            if has_width != has_height {
                errors.push(format!(
                    "{} endpoint family {} must declare width and height together",
                    model.model_id, contract.family
                ));
            }
            if has_default("width") != has_default("height") {
                errors.push(format!(
                    "{} endpoint family {} must default width and height together",
                    model.model_id, contract.family
                ));
            }
        }
        mayhem_proto::ENDPOINT_HF_TEXT_TO_VIDEO => {
            let has_width = contract
                .request_attributes
                .iter()
                .any(|path| path == "parameters.width");
            let has_height = contract
                .request_attributes
                .iter()
                .any(|path| path == "parameters.height");
            if has_width != has_height {
                errors.push(format!(
                    "{} endpoint family {} must declare parameters.width and parameters.height together",
                    model.model_id, contract.family
                ));
            }
            if has_default("parameters.width") != has_default("parameters.height") {
                errors.push(format!(
                    "{} endpoint family {} must default parameters.width and parameters.height together",
                    model.model_id, contract.family
                ));
            }
        }
        mayhem_proto::ENDPOINT_HF_TEXT_TO_IMAGE => {
            for path in [
                "parameters.width",
                "parameters.height",
                "parameters.num_inference_steps",
                "parameters.guidance_scale",
            ] {
                if !contract
                    .request_attributes
                    .iter()
                    .any(|declared| declared == path)
                {
                    errors.push(format!(
                        "{} endpoint family {} must declare {}",
                        model.model_id, contract.family, path
                    ));
                } else if !has_default(path) && !is_required(path) {
                    errors.push(format!(
                        "{} endpoint family {} requires a signed default for {}",
                        model.model_id, contract.family, path
                    ));
                }
            }
        }
        _ => {}
    }
}

fn validate_endpoint_attribute_specs(
    model: &CatalogModel,
    contract: &EndpointFamilyContract,
    errors: &mut Vec<String>,
) {
    let Some(template) = endpoint_template_for_model(model, &contract.family) else {
        return;
    };
    let request_names = contract
        .request_attributes
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let request_spec_names = contract
        .request_attribute_specs
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if request_names != request_spec_names {
        errors.push(format!(
            "{} endpoint family {} request_attribute_specs must exactly cover request_attributes",
            model.model_id, contract.family
        ));
    }
    let response_names = contract
        .response_attributes
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let response_spec_names = contract
        .response_attribute_specs
        .keys()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if response_names != response_spec_names {
        errors.push(format!(
            "{} endpoint family {} response_attribute_specs must exactly cover response_attributes",
            model.model_id, contract.family
        ));
    }
    for (path, spec) in &contract.request_attribute_specs {
        let standard = template.request_attribute_specs.get(path).unwrap_or(spec);
        validate_endpoint_attribute_spec(
            &model.model_id,
            &contract.family,
            "request",
            path,
            spec,
            standard,
            errors,
        );
    }
    let thinking_paths = mayhem_proto::DEEPSEEK_THINKING_PATHS;
    if thinking_paths.iter().any(|path| request_names.contains(path))
        && (!mayhem_proto::deepseek_thinking_contract(&template)
            || !mayhem_proto::deepseek_thinking_contract(contract)
            || thinking_paths
                .into_iter()
                .chain(["reasoning_effort"])
                .any(|path| {
                    contract
                        .request_attribute_specs
                        .get(path)
                        .is_none_or(|spec| spec.default.is_some())
                        || contract.required_request_attributes.iter().any(|required| required == path)
                }))
    {
        errors.push(format!(
            "{} endpoint family {} must declare all DeepSeek thinking controls as optional attributes without request defaults",
            model.model_id, contract.family
        ));
    }
    for (path, spec) in &contract.response_attribute_specs {
        let Some(standard) = template.response_attribute_specs.get(path) else {
            continue;
        };
        validate_endpoint_attribute_spec(
            &model.model_id,
            &contract.family,
            "response",
            path,
            spec,
            standard,
            errors,
        );
    }
    let mut seen_groups = BTreeSet::new();
    for group in &contract.interaction_groups {
        if group.len() < 2 || group.len() > 12 {
            errors.push(format!(
                "{} endpoint family {} interaction group must contain 2..=12 attributes",
                model.model_id, contract.family
            ));
            continue;
        }
        let mut unique = group.clone();
        unique.sort();
        unique.dedup();
        if unique.len() != group.len() {
            errors.push(format!(
                "{} endpoint family {} interaction group duplicates an attribute",
                model.model_id, contract.family
            ));
        }
        for path in group {
            if !request_names.contains(path.as_str()) {
                errors.push(format!(
                    "{} endpoint family {} interaction group references undeclared request attribute {}",
                    model.model_id, contract.family, path
                ));
            }
        }
        if !seen_groups.insert(unique) {
            errors.push(format!(
                "{} endpoint family {} duplicates an interaction group",
                model.model_id, contract.family
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_endpoint_attribute_spec(
    model_id: &str,
    family: &str,
    direction: &str,
    path: &str,
    spec: &mayhem_proto::EndpointAttributeSpec,
    standard: &mayhem_proto::EndpointAttributeSpec,
    errors: &mut Vec<String>,
) {
    let label = format!("{model_id} endpoint family {family} {direction} attribute {path}");
    if spec.value_types.is_empty() {
        errors.push(format!("{label} must declare at least one value type"));
    }
    let unique_types = spec.value_types.iter().collect::<BTreeSet<_>>();
    if unique_types.len() != spec.value_types.len() {
        errors.push(format!("{label} duplicates a value type"));
    }
    for value_type in &spec.value_types {
        if !standard.value_types.contains(value_type) {
            errors.push(format!(
                "{label} widens the task standard with unsupported type {value_type:?}"
            ));
        }
    }
    if spec.minimum.is_some_and(|value| !value.is_finite())
        || spec.maximum.is_some_and(|value| !value.is_finite())
        || matches!((spec.minimum, spec.maximum), (Some(minimum), Some(maximum)) if minimum > maximum)
    {
        errors.push(format!("{label} has invalid numeric bounds"));
    }
    if spec
        .multiple_of
        .is_some_and(|value| !value.is_finite() || value <= 0.0)
    {
        errors.push(format!(
            "{label} multiple_of must be finite and greater than zero"
        ));
    }
    if matches!((spec.min_length, spec.max_length), (Some(minimum), Some(maximum)) if minimum > maximum)
    {
        errors.push(format!("{label} has invalid string-length bounds"));
    }
    if matches!((spec.min_items, spec.max_items), (Some(minimum), Some(maximum)) if minimum > maximum)
    {
        errors.push(format!("{label} has invalid array-length bounds"));
    }
    let scalar_enum_is_within_standard = !spec.enum_values.is_empty()
        && !spec
            .value_types
            .contains(&mayhem_proto::EndpointValueType::Array)
        && spec
            .enum_values
            .iter()
            .all(|value| mayhem_proto::validate_endpoint_attribute_value(standard, value).is_ok());
    if standard.minimum.is_some() && spec.minimum.is_none() && !scalar_enum_is_within_standard {
        errors.push(format!("{label} omits the task-standard minimum"));
    } else if let (Some(standard_minimum), Some(minimum)) = (standard.minimum, spec.minimum) {
        if minimum < standard_minimum {
            errors.push(format!("{label} widens the task-standard minimum"));
        }
    }
    if standard.maximum.is_some() && spec.maximum.is_none() && !scalar_enum_is_within_standard {
        errors.push(format!("{label} omits the task-standard maximum"));
    } else if let (Some(standard_maximum), Some(maximum)) = (standard.maximum, spec.maximum) {
        if maximum > standard_maximum {
            errors.push(format!("{label} widens the task-standard maximum"));
        }
    }
    if let Some(standard_multiple) = standard.multiple_of {
        match spec.multiple_of {
            None if !scalar_enum_is_within_standard => {
                errors.push(format!("{label} omits the task-standard multiple_of"));
            }
            None => {}
            Some(multiple) if multiple.is_finite() && multiple > 0.0 => {
                let quotient = multiple / standard_multiple;
                let tolerance = f64::EPSILON * quotient.abs().max(1.0) * 8.0;
                if (quotient - quotient.round()).abs() > tolerance {
                    errors.push(format!(
                        "{label} widens the task-standard multiple_of constraint"
                    ));
                }
            }
            Some(_) => {}
        }
    }
    if standard.min_length.is_some() && spec.min_length.is_none() && !scalar_enum_is_within_standard
    {
        errors.push(format!("{label} omits the task-standard minimum length"));
    } else if let (Some(standard_minimum), Some(minimum)) = (standard.min_length, spec.min_length) {
        if minimum < standard_minimum {
            errors.push(format!("{label} widens the task-standard minimum length"));
        }
    }
    if standard.max_length.is_some() && spec.max_length.is_none() && !scalar_enum_is_within_standard
    {
        errors.push(format!("{label} omits the task-standard maximum length"));
    } else if let (Some(standard_maximum), Some(maximum)) = (standard.max_length, spec.max_length) {
        if maximum > standard_maximum {
            errors.push(format!("{label} widens the task-standard maximum length"));
        }
    }
    if standard.min_items.is_some() && spec.min_items.is_none() {
        errors.push(format!(
            "{label} omits the task-standard minimum item count"
        ));
    } else if let (Some(standard_minimum), Some(minimum)) = (standard.min_items, spec.min_items) {
        if minimum < standard_minimum {
            errors.push(format!(
                "{label} widens the task-standard minimum item count"
            ));
        }
    }
    if standard.max_items.is_some() && spec.max_items.is_none() {
        errors.push(format!(
            "{label} omits the task-standard maximum item count"
        ));
    } else if let (Some(standard_maximum), Some(maximum)) = (standard.max_items, spec.max_items) {
        if maximum > standard_maximum {
            errors.push(format!(
                "{label} widens the task-standard maximum item count"
            ));
        }
    }
    if !standard.enum_values.is_empty() {
        if spec.enum_values.is_empty()
            || spec
                .enum_values
                .iter()
                .any(|value| !standard.enum_values.contains(value))
        {
            errors.push(format!("{label} widens or omits the task-standard enum"));
        }
    }
    let mut values = spec.calibration_values.iter().collect::<Vec<_>>();
    if let Some(default) = &spec.default {
        values.push(default);
    }
    if values.is_empty() {
        errors.push(format!(
            "{label} has no default or calibration value from which to generate conformance cases"
        ));
    }
    for value in values {
        if endpoint_calibration_marker_is_standard(value, standard) {
            continue;
        }
        if let Err(reason) = mayhem_proto::validate_endpoint_attribute_value(spec, value) {
            errors.push(format!("{label} has invalid declared test value: {reason}"));
        }
    }
}

fn endpoint_calibration_marker_is_standard(
    value: &Value,
    standard: &mayhem_proto::EndpointAttributeSpec,
) -> bool {
    let Some(marker) = value.as_str() else {
        return false;
    };
    marker.strip_prefix('$').is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    }) && (standard.calibration_values.contains(value) || standard.default.as_ref() == Some(value))
}

fn validate_endpoint_attribute_names(
    model_id: &str,
    family: &str,
    field: &str,
    attributes: &[String],
    errors: &mut Vec<String>,
) {
    if attributes.is_empty() || attributes.len() > 128 {
        errors.push(format!(
            "{model_id} endpoint family {family} {field} must contain 1..=128 entries"
        ));
    }
    let mut seen = BTreeSet::new();
    for attribute in attributes {
        if !valid_endpoint_attribute_name(attribute) {
            errors.push(format!(
                "{model_id} endpoint family {family} has invalid {field} entry {attribute}"
            ));
        }
        if !seen.insert(attribute) {
            errors.push(format!(
                "{model_id} endpoint family {family} duplicates {field} entry {attribute}"
            ));
        }
    }
}

fn valid_endpoint_attribute_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'[' | b']' | b'-')
        })
}

fn valid_endpoint_family(family: &str) -> bool {
    matches!(
        family,
        mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS
            | mayhem_proto::ENDPOINT_OPENAI_COMPLETIONS
            | mayhem_proto::ENDPOINT_OPENAI_RESPONSES
            | mayhem_proto::ENDPOINT_HF_MULTIMODAL_CHAT
            | mayhem_proto::ENDPOINT_OPENAI_EMBEDDINGS
            | mayhem_proto::ENDPOINT_HF_FEATURE_EXTRACTION
            | mayhem_proto::ENDPOINT_OPENAI_IMAGE_GENERATIONS
            | mayhem_proto::ENDPOINT_HF_TEXT_TO_IMAGE
            | mayhem_proto::ENDPOINT_OPENAI_AUDIO_TRANSCRIPTIONS
            | mayhem_proto::ENDPOINT_HF_AUTOMATIC_SPEECH_RECOGNITION
            | mayhem_proto::ENDPOINT_OPENAI_AUDIO_SPEECH
            | mayhem_proto::ENDPOINT_HF_TEXT_TO_SPEECH
            | mayhem_proto::ENDPOINT_OPENAI_VIDEOS
            | mayhem_proto::ENDPOINT_HF_TEXT_TO_VIDEO
            | mayhem_proto::ENDPOINT_MAYHEM_AUDIO_GENERATIONS
            | mayhem_proto::ENDPOINT_MAYHEM_MUSIC_GENERATIONS
            | mayhem_proto::ENDPOINT_HF_TEXT_TO_AUDIO
            | mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS
            | mayhem_proto::ENDPOINT_MAYHEM_DECISIONS
    )
}

fn required_endpoint_families(model: &CatalogModel) -> BTreeSet<&'static str> {
    if model.workflow.is_some()
        || model
            .adapter
            .endpoint_families
            .iter()
            .any(|contract| contract.family == mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS)
    {
        return BTreeSet::from([mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS]);
    }
    let mut required =
        required_endpoint_family_names(&model.model_class, &model.adapter.modality_set);
    let tools_only = model.model_class == DEFAULT_MODEL_CLASS
        && model.caps.tools
        && model.adapter.endpoint_families.iter().any(|contract| {
            matches!(
                contract.family.as_str(),
                mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS
                    | mayhem_proto::ENDPOINT_OPENAI_RESPONSES
            ) && contract
                .required_request_attributes
                .iter()
                .any(|attribute| attribute == "tools")
        });
    if tools_only {
        required.remove(mayhem_proto::ENDPOINT_OPENAI_COMPLETIONS);
    }
    required
}

fn required_endpoint_family_names(
    model_class: &str,
    modalities: &[String],
) -> BTreeSet<&'static str> {
    let mut required = match model_class {
        DEFAULT_MODEL_CLASS => BTreeSet::from([
            mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS,
            mayhem_proto::ENDPOINT_OPENAI_COMPLETIONS,
            mayhem_proto::ENDPOINT_OPENAI_RESPONSES,
        ]),
        MODEL_CLASS_EMBEDDING => BTreeSet::from([
            mayhem_proto::ENDPOINT_OPENAI_EMBEDDINGS,
            mayhem_proto::ENDPOINT_HF_FEATURE_EXTRACTION,
        ]),
        MODEL_CLASS_IMAGE_GENERATION => BTreeSet::from([
            mayhem_proto::ENDPOINT_OPENAI_IMAGE_GENERATIONS,
            mayhem_proto::ENDPOINT_HF_TEXT_TO_IMAGE,
        ]),
        MODEL_CLASS_VIDEO_GENERATION => BTreeSet::from([
            mayhem_proto::ENDPOINT_OPENAI_VIDEOS,
            mayhem_proto::ENDPOINT_HF_TEXT_TO_VIDEO,
        ]),
        MODEL_CLASS_TTS => BTreeSet::from([
            mayhem_proto::ENDPOINT_OPENAI_AUDIO_SPEECH,
            mayhem_proto::ENDPOINT_HF_TEXT_TO_SPEECH,
        ]),
        MODEL_CLASS_STT => BTreeSet::from([
            mayhem_proto::ENDPOINT_OPENAI_AUDIO_TRANSCRIPTIONS,
            mayhem_proto::ENDPOINT_HF_AUTOMATIC_SPEECH_RECOGNITION,
        ]),
        MODEL_CLASS_AUDIO_GENERATION => BTreeSet::from([
            mayhem_proto::ENDPOINT_MAYHEM_AUDIO_GENERATIONS,
            mayhem_proto::ENDPOINT_HF_TEXT_TO_AUDIO,
        ]),
        MODEL_CLASS_MUSIC_GENERATION => BTreeSet::from([
            mayhem_proto::ENDPOINT_MAYHEM_MUSIC_GENERATIONS,
            mayhem_proto::ENDPOINT_MAYHEM_AUDIO_GENERATIONS,
            mayhem_proto::ENDPOINT_HF_TEXT_TO_AUDIO,
        ]),
        MODEL_CLASS_WORKFLOW => BTreeSet::from([mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS]),
        MODEL_CLASS_DECISION => BTreeSet::from([mayhem_proto::ENDPOINT_MAYHEM_DECISIONS]),
        _ => BTreeSet::new(),
    };
    if model_class == DEFAULT_MODEL_CLASS
        && modalities
            .iter()
            .any(|modality| matches!(modality.as_str(), "image" | "audio" | "video"))
    {
        required.insert(mayhem_proto::ENDPOINT_HF_MULTIMODAL_CHAT);
    }
    required
}

fn endpoint_family_allowed_for_model(model: &CatalogModel, family: &str) -> bool {
    match model.model_class.as_str() {
        DEFAULT_MODEL_CLASS => {
            matches!(
                family,
                mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS
                    | mayhem_proto::ENDPOINT_OPENAI_COMPLETIONS
                    | mayhem_proto::ENDPOINT_OPENAI_RESPONSES
            ) || (family == mayhem_proto::ENDPOINT_HF_MULTIMODAL_CHAT
                && model
                    .adapter
                    .modality_set
                    .iter()
                    .any(|modality| matches!(modality.as_str(), "image" | "audio" | "video")))
        }
        MODEL_CLASS_EMBEDDING => matches!(
            family,
            mayhem_proto::ENDPOINT_OPENAI_EMBEDDINGS | mayhem_proto::ENDPOINT_HF_FEATURE_EXTRACTION
        ),
        MODEL_CLASS_IMAGE_GENERATION => matches!(
            family,
            mayhem_proto::ENDPOINT_OPENAI_IMAGE_GENERATIONS
                | mayhem_proto::ENDPOINT_HF_TEXT_TO_IMAGE
                | mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS
        ),
        MODEL_CLASS_VIDEO_GENERATION => matches!(
            family,
            mayhem_proto::ENDPOINT_OPENAI_VIDEOS
                | mayhem_proto::ENDPOINT_HF_TEXT_TO_VIDEO
                | mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS
        ),
        MODEL_CLASS_TTS => matches!(
            family,
            mayhem_proto::ENDPOINT_OPENAI_AUDIO_SPEECH | mayhem_proto::ENDPOINT_HF_TEXT_TO_SPEECH
        ),
        MODEL_CLASS_STT => matches!(
            family,
            mayhem_proto::ENDPOINT_OPENAI_AUDIO_TRANSCRIPTIONS
                | mayhem_proto::ENDPOINT_HF_AUTOMATIC_SPEECH_RECOGNITION
        ),
        MODEL_CLASS_AUDIO_GENERATION => matches!(
            family,
            mayhem_proto::ENDPOINT_MAYHEM_AUDIO_GENERATIONS
                | mayhem_proto::ENDPOINT_HF_TEXT_TO_AUDIO
                | mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS
        ),
        MODEL_CLASS_MUSIC_GENERATION => matches!(
            family,
            mayhem_proto::ENDPOINT_MAYHEM_MUSIC_GENERATIONS
                | mayhem_proto::ENDPOINT_MAYHEM_AUDIO_GENERATIONS
                | mayhem_proto::ENDPOINT_HF_TEXT_TO_AUDIO
                | mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS
        ),
        MODEL_CLASS_WORKFLOW => family == mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS,
        MODEL_CLASS_DECISION => family == mayhem_proto::ENDPOINT_MAYHEM_DECISIONS,
        _ => false,
    }
}

fn valid_adapter_modality(modality: &str) -> bool {
    matches!(modality, "text" | "embedding" | "image" | "video" | "audio")
}

fn adapter_modality_allowed(model: &CatalogModel, modality: &str) -> bool {
    model
        .modality_assessment
        .detected
        .iter()
        .any(|detected| detected == modality)
}

fn model_has_input_modality(model: &CatalogModel, modality: &str) -> bool {
    model
        .adapter
        .modality_set
        .iter()
        .any(|entry| entry == modality)
        && model
            .modality_assessment
            .detected
            .iter()
            .any(|entry| entry == modality)
}

fn validate_artifact(
    model_id: &str,
    tier: &str,
    name: &str,
    artifact: &CatalogArtifact,
    errors: &mut Vec<String>,
) {
    validate_artifact_with_engine_policy(model_id, tier, name, artifact, true, errors);
}

fn validate_artifact_with_engine_policy(
    model_id: &str,
    tier: &str,
    name: &str,
    artifact: &CatalogArtifact,
    require_known_engine: bool,
    errors: &mut Vec<String>,
) {
    use crate::managed_openai_compatible::deepseek;
    if model_id.eq_ignore_ascii_case(deepseek::MODEL_ID)
        || model_id.eq_ignore_ascii_case(mayhem_proto::DEEPSEEK_V41_1214_NATIVE_MODEL_ID)
        || artifact.openai_compatible.as_ref().is_some_and(|binding| binding.runtime_id == deepseek::RUNTIME_ID)
    {
        if !mayhem_proto::is_native_deepseek_v41(model_id) || name != "iq2-xxs" || artifact.engine != "openai-compatible"
            || !artifact.openai_compatible.as_ref().is_some_and(|binding| {
                binding.served_model == model_id && deepseek::matches_catalog_binding(binding)
            })
        {
            errors.push(format!("{model_id}/{name} requires the signed DeepSeek IQ2_XXS RTX runtime with image and prefix cache support"));
        }
    }
    let qwen4_runtime = artifact.openai_compatible.as_ref();
    use crate::managed_openai_compatible::infernix;
    if model_id.eq_ignore_ascii_case(mayhem_proto::QWEN4_INFERNIX_MODEL_ID)
        || qwen4_runtime.is_some_and(|b| b.runtime_id == infernix::RUNTIME_ID || b.implementation == "infernix")
    {
        if model_id != mayhem_proto::QWEN4_INFERNIX_MODEL_ID
            || name != "q8all" || artifact.engine != "openai-compatible"
            || !qwen4_runtime.is_some_and(infernix::matches_catalog_binding)
            || !artifact.sidecars.get("infernix_server").is_some_and(|file| {
                qwen4_runtime.is_some_and(|b| infernix::matches_server(&b.runtime_revision, file.weights_bytes, &file.source_sha256))
            })
        {
            errors.push(format!("{model_id}/{name} requires the signed Qwen4 Infernix checkpoint, engine, cache and slot profile"));
        }
    }
    let is_qwen4_model = model_id.eq_ignore_ascii_case(QWEN4_GB10_MODEL_ID);
    if is_qwen4_model
        || qwen4_runtime.is_some_and(|binding| binding.runtime_id == QWEN4_GB10_RUNTIME_ID)
    {
        // The managed vLLM adapter validates the build and fills /kv_cache_dtype
        // from the owned process's initialized CacheConfig metric.
        let matches_qwen4_recipe = qwen4_runtime.is_some_and(|binding| {
            binding.runtime_id == QWEN4_GB10_RUNTIME_ID
                && binding.implementation == "vllm"
                && binding.runtime_revision == QWEN4_GB10_RUNTIME_REVISION
                && binding.implementation_version == QWEN4_GB10_RUNTIME_BUILD
                && binding.container_image_digest == QWEN4_GB10_IMAGE_DIGEST
                && binding.served_model == QWEN4_GB10_MODEL_ID
                && capacity::matches_recipe(
                    QWEN4_RECIPE,
                    binding.max_concurrent,
                    &binding.runtime_recipe_sha256,
                )
                && binding.capabilities.contains("prefix_cache")
                && binding
                    .server_info_checks
                    .get("/version")
                    .and_then(Value::as_str)
                    == Some(QWEN4_GB10_RUNTIME_BUILD)
                && binding
                    .server_info_checks
                    .get("/kv_cache_dtype")
                    .and_then(Value::as_str)
                    == Some("fp8")
        });
        if model_id != QWEN4_GB10_MODEL_ID
            || name != "nvfp4"
            || artifact.engine != "openai-compatible"
            || !matches_qwen4_recipe
        {
            errors.push(format!(
                "{model_id}/{name} Qwen4 GB10 requires its exact signed managed vLLM recipe, FP8 cache check and prefix caching"
            ));
        }
    }
    if require_known_engine
        && !matches!(
            artifact.engine.as_str(),
            "llama.cpp"
                | "mlx"
                | "trt-llm"
                | "vllm"
                | "stable-diffusion.cpp"
                | "comfyui"
                | "ace-step"
                | "chatterbox"
                | "laya"
                | "needle-cpu"
                | "needle-gpu"
                | "sulphur"
                | "transformers-asr"
                | "whisper.cpp"
                | "piper"
                | "openai-compatible"
        )
    {
        errors.push(format!(
            "{model_id}/{name} has unsupported engine {}",
            artifact.engine
        ));
    }
    match (&*artifact.engine, artifact.openai_compatible.as_ref()) {
        ("openai-compatible", Some(binding)) => {
            if let Err(error) = binding.validate() {
                errors.push(format!(
                    "{model_id}/{name} invalid openai_compatible runtime binding: {error}"
                ));
            }
            match artifact.sidecars.get(&binding.runtime_recipe_sidecar) {
                Some(recipe) if recipe.source_sha256 == binding.runtime_recipe_sha256 => {}
                Some(_) => errors.push(format!(
                    "{model_id}/{name} runtime recipe sidecar hash does not match openai_compatible.runtime_recipe_sha256"
                )),
                None => errors.push(format!(
                    "{model_id}/{name} is missing openai_compatible runtime recipe sidecar {}",
                    binding.runtime_recipe_sidecar
                )),
            }
            match artifact.sidecars.get(&binding.snapshot_manifest_sidecar) {
                Some(manifest) if manifest.source_sha256 == binding.snapshot_manifest_sha256 => {
                    if artifact.path != manifest.path
                        || artifact.source_sha256.as_deref()
                            != Some(manifest.source_sha256.as_str())
                    {
                        errors.push(format!(
                            "{model_id}/{name} primary path/hash must bind the same snapshot manifest object as openai_compatible.snapshot_manifest_sidecar"
                        ));
                    }
                }
                Some(_) => errors.push(format!(
                    "{model_id}/{name} snapshot manifest sidecar hash does not match openai_compatible.snapshot_manifest_sha256"
                )),
                None => errors.push(format!(
                    "{model_id}/{name} is missing openai_compatible snapshot manifest sidecar {}",
                    binding.snapshot_manifest_sidecar
                )),
            }
        }
        ("openai-compatible", None) => errors.push(format!(
            "{model_id}/{name} openai-compatible engine requires a signed openai_compatible runtime binding"
        )),
        (_, Some(_)) => errors.push(format!(
            "{model_id}/{name} openai_compatible runtime binding requires engine openai-compatible"
        )),
        _ => {}
    }
    validate_source(
        model_id,
        &format!("artifacts.{name}.source"),
        &artifact.source,
        errors,
    );
    if let Some(source) = &artifact.upstream_source {
        validate_source(
            model_id,
            &format!("artifacts.{name}.upstream_source"),
            source,
            errors,
        );
    }
    if artifact.path.trim().is_empty() {
        errors.push(format!("{model_id}/{name} path is required"));
    } else {
        errors.extend(
            validate_huggingface_path(model_id, &format!("artifacts.{name}.path"), &artifact.path)
                .err()
                .unwrap_or_default(),
        );
    }
    if !is_hex_len(&artifact.artifact_root, 64) {
        errors.push(format!(
            "{model_id}/{name} artifact_root must be 32-byte hex"
        ));
    }
    if artifact.artifact_root_kind.trim().is_empty() {
        errors.push(format!("{model_id}/{name} artifact_root_kind is required"));
    }
    if tier == "launch" && artifact.artifact_root_kind != "blake3_merkle_v1" {
        errors.push(format!(
            "{model_id}/{name} launch artifact_root_kind must be blake3_merkle_v1"
        ));
    }
    if artifact.weights_bytes == 0 {
        errors.push(format!("{model_id}/{name} weights_bytes must be positive"));
    }
    if let Some(value) = &artifact.source_sha256 {
        if !is_hex_len(value, 64) {
            errors.push(format!(
                "{model_id}/{name} source_sha256 must be 32-byte hex"
            ));
        }
    }
    if tier == "launch" && artifact.source_sha256.is_none() {
        errors.push(format!(
            "{model_id}/{name} launch source_sha256 is required"
        ));
    }
    if let Some(value) = &artifact.tokenizer_sha256 {
        if !is_hex_len(value, 64) {
            errors.push(format!(
                "{model_id}/{name} tokenizer_sha256 must be 32-byte hex"
            ));
        }
    }
    if let Some(value) = &artifact.chat_template_sha256 {
        if !is_hex_len(value, 64) {
            errors.push(format!(
                "{model_id}/{name} chat_template_sha256 must be 32-byte hex"
            ));
        }
    }
    if matches!(
        artifact.engine.as_str(),
        "trt-llm" | "vllm" | "openai-compatible"
    ) && artifact.min_compute_cap.is_none()
    {
        errors.push(format!(
            "{model_id}/{name} {} artifact needs min_compute_cap",
            artifact.engine
        ));
    }
    if artifact.engine == "vllm" {
        for required in [
            "vllm_config",
            "vllm_tokenizer_json",
            "vllm_tokenizer_config",
        ] {
            if !artifact.sidecars.contains_key(required) {
                errors.push(format!(
                    "{model_id}/{name} vllm artifact needs sidecar {required}"
                ));
            }
        }
    }
    if artifact.engine == "transformers-asr" {
        for (required, expected_path) in [
            ("transformers_config", "config.json"),
            ("transformers_generation_config", "generation_config.json"),
            ("transformers_processor_config", "processor_config.json"),
            ("transformers_tokenizer_json", "tokenizer.json"),
            ("transformers_tokenizer_config", "tokenizer_config.json"),
        ] {
            match artifact.sidecars.get(required) {
                Some(sidecar) if sidecar.path == expected_path => {}
                Some(sidecar) => errors.push(format!(
                    "{model_id}/{name} transformers-asr sidecar {required} must use path {expected_path}, got {}",
                    sidecar.path
                )),
                None => errors.push(format!(
                    "{model_id}/{name} transformers-asr artifact needs sidecar {required}"
                )),
            }
        }
    }
    if artifact.engine == "ace-step" {
        if artifact.path != "model.safetensors" {
            errors.push(format!(
                "{model_id}/{name} ace-step primary artifact must use path model.safetensors, got {}",
                artifact.path
            ));
        }
        for (required, expected_path) in ACE_STEP_REQUIRED_SIDECARS {
            match artifact.sidecars.get(*required) {
                Some(sidecar) if sidecar.path == *expected_path => {}
                Some(sidecar) => errors.push(format!(
                    "{model_id}/{name} ace-step sidecar {required} must use path {expected_path}, got {}",
                    sidecar.path
                )),
                None => errors.push(format!(
                    "{model_id}/{name} ace-step artifact needs sidecar {required}"
                )),
            }
        }
        let required = ACE_STEP_REQUIRED_SIDECARS
            .iter()
            .map(|(name, _)| *name)
            .collect::<BTreeSet<_>>();
        for sidecar_name in artifact.sidecars.keys() {
            if !required.contains(sidecar_name.as_str()) {
                errors.push(format!(
                    "{model_id}/{name} ace-step artifact has unapproved sidecar {sidecar_name}"
                ));
            }
        }
    }
    if artifact.engine == "chatterbox" {
        let upstream = artifact
            .upstream_source
            .as_ref()
            .unwrap_or(&artifact.source);
        if artifact.source.kind != "huggingface"
            || upstream.kind != "huggingface"
            || upstream.repo != CHATTERBOX_MODEL_REPO
            || upstream.revision != mayhem_engine::CHATTERBOX_MODEL_REVISION
        {
            errors.push(format!(
                "{model_id}/{name} chatterbox upstream source must be huggingface {CHATTERBOX_MODEL_REPO}@{}",
                mayhem_engine::CHATTERBOX_MODEL_REVISION
            ));
        }
        if artifact.path != CHATTERBOX_PRIMARY_PATH {
            errors.push(format!(
                "{model_id}/{name} chatterbox primary artifact must use path {CHATTERBOX_PRIMARY_PATH}, got {}",
                artifact.path
            ));
        }
        for (required, expected_path) in CHATTERBOX_REQUIRED_SIDECARS {
            match artifact.sidecars.get(*required) {
                Some(sidecar) => {
                    let upstream = sidecar.upstream_source.as_ref().unwrap_or(&sidecar.source);
                    if sidecar.path != *expected_path
                        || sidecar.source != artifact.source
                        || upstream.kind != "huggingface"
                        || upstream.repo != CHATTERBOX_MODEL_REPO
                        || upstream.revision != mayhem_engine::CHATTERBOX_MODEL_REVISION
                    {
                        errors.push(format!(
                            "{model_id}/{name} chatterbox sidecar {required} must share the primary release source and bind upstream {CHATTERBOX_MODEL_REPO}@{} path {expected_path}, got {}@{} path {}",
                            mayhem_engine::CHATTERBOX_MODEL_REVISION,
                            sidecar.source.repo,
                            sidecar.source.revision,
                            sidecar.path
                        ));
                    }
                }
                None => errors.push(format!(
                    "{model_id}/{name} chatterbox artifact needs sidecar {required}"
                )),
            }
        }
        let required = CHATTERBOX_REQUIRED_SIDECARS
            .iter()
            .map(|(sidecar, _)| *sidecar)
            .collect::<BTreeSet<_>>();
        for sidecar_name in artifact.sidecars.keys() {
            if !required.contains(sidecar_name.as_str()) {
                errors.push(format!(
                    "{model_id}/{name} chatterbox artifact has unapproved sidecar {sidecar_name}"
                ));
            }
        }
    }
    if matches!(artifact.engine.as_str(), "needle-cpu" | "needle-gpu") {
        validate_needle_artifact(model_id, name, artifact, errors);
    }
    if artifact.engine == "sulphur" {
        let lower_path = artifact.path.to_ascii_lowercase();
        let is_gguf = lower_path.ends_with(".gguf");
        let is_mlx = lower_path.ends_with(".safetensors");
        if !is_gguf && !is_mlx {
            errors.push(format!(
                "{model_id}/{name} sulphur primary artifact must be GGUF or safetensors, got {}",
                artifact.path
            ));
        }
        let has_parent = Path::new(&artifact.path)
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty());
        if is_gguf && has_parent {
            errors.push(format!(
                "{model_id}/{name} sulphur GGUF primary artifact must be at the signed bundle root, got {}",
                artifact.path
            ));
        }
        if is_mlx && !has_parent {
            errors.push(format!(
                "{model_id}/{name} sulphur MLX primary artifact must be inside its signed artifact directory, got {}",
                artifact.path
            ));
        }
        let expected_manifest_path = if is_mlx {
            SULPHUR_MLX_MANIFEST_PATH
        } else {
            SULPHUR_CUDA_MANIFEST_PATH
        };
        match artifact.sidecars.get(SULPHUR_MANIFEST_SIDECAR) {
            Some(sidecar) if sidecar.path == expected_manifest_path => {}
            Some(sidecar) => errors.push(format!(
                "{model_id}/{name} sulphur sidecar {SULPHUR_MANIFEST_SIDECAR} must use path {expected_manifest_path}, got {}",
                sidecar.path
            )),
            None => errors.push(format!(
                "{model_id}/{name} sulphur artifact needs sidecar {SULPHUR_MANIFEST_SIDECAR}"
            )),
        }
        for (sidecar_name, expected_path) in [
            (
                SULPHUR_PROMPT_ENHANCER_MODEL_SIDECAR,
                SULPHUR_PROMPT_ENHANCER_MODEL_PATH,
            ),
            (
                SULPHUR_PROMPT_ENHANCER_PROJECTOR_SIDECAR,
                SULPHUR_PROMPT_ENHANCER_PROJECTOR_PATH,
            ),
        ] {
            match artifact.sidecars.get(sidecar_name) {
                Some(sidecar) if sidecar.path == expected_path => {}
                Some(sidecar) => errors.push(format!(
                    "{model_id}/{name} sulphur sidecar {sidecar_name} must use path {expected_path}, got {}",
                    sidecar.path
                )),
                None => errors.push(format!(
                    "{model_id}/{name} sulphur artifact needs sidecar {sidecar_name}"
                )),
            }
        }
    }
    if let Some(profile) = &artifact.kv_cache {
        if profile.full_attention_layers == 0
            || profile.total_layers == 0
            || profile.full_attention_layers > profile.total_layers
        {
            errors.push(format!(
                "{model_id}/{name} KV-cache profile requires 0 < full_attention_layers <= total_layers"
            ));
        }
        if profile.bytes_per_token == 0 {
            errors.push(format!(
                "{model_id}/{name} KV-cache profile bytes_per_token must be positive"
            ));
        }
        if profile.measurement_source.trim().is_empty() || profile.measurement_source.len() > 256 {
            errors.push(format!(
                "{model_id}/{name} KV-cache profile measurement_source must be 1..=256 bytes"
            ));
        }
        match artifact.engine.as_str() {
            "llama.cpp" => {
                let expected_bits = match profile.dtype.as_str() {
                    "f32" => Some(32),
                    "f16" => Some(16),
                    "q4_0" | "q4_1" | "iq4_nl" => Some(4),
                    "q5_0" | "q5_1" => Some(5),
                    "q8_0" => Some(8),
                    _ => None,
                };
                match expected_bits {
                    Some(bits) if bits == profile.bits => {}
                    Some(bits) => errors.push(format!(
                        "{model_id}/{name} llama.cpp KV-cache dtype {} requires bits={bits}, got {}",
                        profile.dtype, profile.bits
                    )),
                    None => errors.push(format!(
                        "{model_id}/{name} has unsupported llama.cpp KV-cache dtype {}",
                        profile.dtype
                    )),
                }
            }
            "mlx" => {
                let expected_bits = match profile.dtype.as_str() {
                    "q4" => Some(4),
                    "q8" => Some(8),
                    _ => None,
                };
                match expected_bits {
                    Some(bits) if bits == profile.bits => {}
                    Some(bits) => errors.push(format!(
                        "{model_id}/{name} MLX KV-cache dtype {} requires bits={bits}, got {}",
                        profile.dtype, profile.bits
                    )),
                    None => errors.push(format!(
                        "{model_id}/{name} has unsupported MLX KV-cache dtype {}",
                        profile.dtype
                    )),
                }
                if !matches!(profile.group_size, 32 | 64 | 128) {
                    errors.push(format!(
                        "{model_id}/{name} MLX KV-cache group_size must be 32, 64, or 128"
                    ));
                }
            }
            "vllm" => {
                let expected_bits = vllm_kv_cache_expected_bits(&profile.dtype);
                match expected_bits {
                    Some(bits) if bits == profile.bits => {}
                    Some(bits) => errors.push(format!(
                        "{model_id}/{name} vLLM KV-cache dtype {} requires bits={bits}, got {}",
                        profile.dtype, profile.bits
                    )),
                    None => errors.push(format!(
                        "{model_id}/{name} has unsupported vLLM KV-cache dtype {}",
                        profile.dtype
                    )),
                }
                if profile.group_size != 1 {
                    errors.push(format!(
                        "{model_id}/{name} vLLM KV-cache group_size must be 1"
                    ));
                }
                if profile.quantized_start_tokens != 0 {
                    errors.push(format!(
                        "{model_id}/{name} vLLM KV-cache quantized_start_tokens must be 0"
                    ));
                }
            }
            "openai-compatible" => {
                let signed_dtype = artifact
                    .openai_compatible
                    .as_ref()
                    .and_then(|binding| binding.server_info_checks.get("/kv_cache_dtype"))
                    .and_then(Value::as_str);
                if signed_dtype != Some(profile.dtype.as_str()) {
                    errors.push(format!(
                        "{model_id}/{name} OpenAI-compatible KV-cache dtype {} must match the signed /server_info /kv_cache_dtype check",
                        profile.dtype
                    ));
                }
                let expected_bits = if artifact.openai_compatible.as_ref()
                    .is_some_and(|binding| binding.implementation == "infernix") {
                    (profile.dtype == "int8").then_some(8)
                } else {
                    vllm_kv_cache_expected_bits(&profile.dtype)
                };
                match expected_bits {
                    Some(bits) if bits == profile.bits => {}
                    Some(bits) => errors.push(format!(
                        "{model_id}/{name} OpenAI-compatible KV-cache dtype {} requires bits={bits}, got {}",
                        profile.dtype, profile.bits
                    )),
                    None => errors.push(format!(
                        "{model_id}/{name} has unsupported OpenAI-compatible KV-cache dtype {}",
                        profile.dtype
                    )),
                }
                if profile.group_size != 1 {
                    errors.push(format!(
                        "{model_id}/{name} OpenAI-compatible KV-cache group_size must be 1"
                    ));
                }
                if profile.quantized_start_tokens != 0 {
                    errors.push(format!(
                        "{model_id}/{name} OpenAI-compatible KV-cache quantized_start_tokens must be 0"
                    ));
                }
            }
            _ => errors.push(format!(
                "{model_id}/{name} declares a KV-cache profile for unsupported engine {}",
                artifact.engine
            )),
        }
    }
    if artifact.mlx_runtime.multimodal && artifact.engine != "mlx" {
        errors.push(format!(
            "{model_id}/{name} declares MLX multimodal runtime semantics for engine {}",
            artifact.engine
        ));
    }
    match (&artifact.stable_diffusion_cpp, artifact.engine.as_str()) {
        (Some(config), "stable-diffusion.cpp") => {
            if let Err(error) = config.validate() {
                errors.push(format!(
                    "{model_id}/{name} has invalid stable_diffusion_cpp config: {error}"
                ));
            }
            if config.separate_diffusion_model {
                for required in ["text_encoder", "vae"] {
                    if !artifact.sidecars.contains_key(required) {
                        errors.push(format!(
                            "{model_id}/{name} split stable-diffusion.cpp artifact needs sidecar {required}"
                        ));
                    }
                }
            }
        }
        (None, "stable-diffusion.cpp") => errors.push(format!(
            "{model_id}/{name} stable-diffusion.cpp artifact must declare stable_diffusion_cpp semantics"
        )),
        (Some(_), _) => errors.push(format!(
            "{model_id}/{name} declares stable_diffusion_cpp config for engine {}",
            artifact.engine
        )),
        (None, _) => {}
    }
    for (sidecar_name, sidecar) in &artifact.sidecars {
        validate_artifact_sidecar(model_id, name, tier, sidecar_name, sidecar, errors);
    }
    let _ = (artifact.download_check, &artifact.notes);
}

const ACE_STEP_REQUIRED_SIDECARS: &[(&str, &str)] = &[
    ("ace_dit_config", "config.json"),
    ("ace_dit_configuration", "configuration_acestep_v15.py"),
    ("ace_dit_modeling", "modeling_acestep_v15_base.py"),
    ("ace_dit_apg_guidance", "apg_guidance.py"),
    ("ace_dit_silence_latent", "silence_latent.pt"),
    (
        "ace_embedding_added_tokens",
        "Qwen3-Embedding-0.6B/added_tokens.json",
    ),
    (
        "ace_embedding_chat_template",
        "Qwen3-Embedding-0.6B/chat_template.jinja",
    ),
    ("ace_embedding_config", "Qwen3-Embedding-0.6B/config.json"),
    ("ace_embedding_merges", "Qwen3-Embedding-0.6B/merges.txt"),
    (
        "ace_embedding_model",
        "Qwen3-Embedding-0.6B/model.safetensors",
    ),
    (
        "ace_embedding_special_tokens",
        "Qwen3-Embedding-0.6B/special_tokens_map.json",
    ),
    (
        "ace_embedding_tokenizer",
        "Qwen3-Embedding-0.6B/tokenizer.json",
    ),
    (
        "ace_embedding_tokenizer_config",
        "Qwen3-Embedding-0.6B/tokenizer_config.json",
    ),
    ("ace_embedding_vocab", "Qwen3-Embedding-0.6B/vocab.json"),
    (
        "ace_lm_added_tokens",
        "acestep-5Hz-lm-1.7B/added_tokens.json",
    ),
    (
        "ace_lm_chat_template",
        "acestep-5Hz-lm-1.7B/chat_template.jinja",
    ),
    ("ace_lm_config", "acestep-5Hz-lm-1.7B/config.json"),
    ("ace_lm_merges", "acestep-5Hz-lm-1.7B/merges.txt"),
    ("ace_lm_model", "acestep-5Hz-lm-1.7B/model.safetensors"),
    (
        "ace_lm_special_tokens",
        "acestep-5Hz-lm-1.7B/special_tokens_map.json",
    ),
    ("ace_lm_tokenizer", "acestep-5Hz-lm-1.7B/tokenizer.json"),
    (
        "ace_lm_tokenizer_config",
        "acestep-5Hz-lm-1.7B/tokenizer_config.json",
    ),
    ("ace_lm_vocab", "acestep-5Hz-lm-1.7B/vocab.json"),
    ("ace_vae_config", "vae/config.json"),
    ("ace_vae_model", "vae/diffusion_pytorch_model.safetensors"),
];

const SULPHUR_MANIFEST_SIDECAR: &str = "sulphur_runtime_manifest";
const SULPHUR_CUDA_MANIFEST_PATH: &str = "mayhem-sulphur-runtime.json";
const SULPHUR_MLX_MANIFEST_PATH: &str = "mayhem-sulphur-mlx-runtime.json";
const SULPHUR_PROMPT_ENHANCER_MODEL_SIDECAR: &str = "prompt_enhancer_model";
const SULPHUR_PROMPT_ENHANCER_PROJECTOR_SIDECAR: &str = "prompt_enhancer_mmproj";
const SULPHUR_PROMPT_ENHANCER_MODEL_PATH: &str =
    "prompt_enhancer_uncensored/prompt_enhancer_uncensored-q8_0.gguf";
const SULPHUR_PROMPT_ENHANCER_PROJECTOR_PATH: &str =
    "prompt_enhancer_uncensored/mmproj-prompt_enhancer_uncensored.gguf";
const CHATTERBOX_MODEL_REPO: &str = "ResembleAI/chatterbox";
const CHATTERBOX_PRIMARY_PATH: &str = "t3_cfg.safetensors";
const CHATTERBOX_OPENAI_REQUEST_ATTRIBUTES: &[&str] = &[
    "model",
    "input",
    "voice",
    "response_format",
    "reference_audio",
    "reference_audio.data",
    "reference_audio.encoding",
    "reference_audio.content_type",
    "exaggeration",
    "cfg_weight",
    "temperature",
    "min_p",
    "top_p",
    "repetition_penalty",
    "seed",
];
const CHATTERBOX_OPENAI_REQUIRED_REQUEST_ATTRIBUTES: &[&str] = &["model", "input", "voice"];
const CHATTERBOX_HF_REQUEST_ATTRIBUTES: &[&str] = &[
    "inputs",
    "parameters.generation_parameters.temperature",
    "parameters.generation_parameters.top_p",
    "parameters.voice",
    "parameters.reference_audio",
    "parameters.reference_audio.data",
    "parameters.reference_audio.encoding",
    "parameters.reference_audio.content_type",
    "parameters.exaggeration",
    "parameters.cfg_weight",
    "parameters.seed",
    "parameters.generation_parameters.min_p",
    "parameters.generation_parameters.repetition_penalty",
];
const CHATTERBOX_HF_REQUIRED_REQUEST_ATTRIBUTES: &[&str] = &["inputs"];
const CHATTERBOX_RESPONSE_ATTRIBUTES: &[&str] = &["audio", "content_type", "usage", "mayhem"];
const CHATTERBOX_OPENAI_CONTROL_SPECS: &[(&str, EndpointValueType, f64, f64, f64)] = &[
    ("exaggeration", EndpointValueType::Number, 0.5, 0.25, 2.0),
    ("cfg_weight", EndpointValueType::Number, 0.5, 0.0, 1.0),
    ("temperature", EndpointValueType::Number, 0.8, 0.05, 5.0),
    ("min_p", EndpointValueType::Number, 0.05, 0.0, 1.0),
    ("top_p", EndpointValueType::Number, 1.0, 0.0, 1.0),
    (
        "repetition_penalty",
        EndpointValueType::Number,
        1.2,
        1.0,
        2.0,
    ),
    (
        "seed",
        EndpointValueType::Integer,
        7.0,
        0.0,
        u32::MAX as f64,
    ),
];
const CHATTERBOX_HF_CONTROL_SPECS: &[(&str, EndpointValueType, f64, f64, f64)] = &[
    (
        "parameters.exaggeration",
        EndpointValueType::Number,
        0.5,
        0.25,
        2.0,
    ),
    (
        "parameters.cfg_weight",
        EndpointValueType::Number,
        0.5,
        0.0,
        1.0,
    ),
    (
        "parameters.generation_parameters.temperature",
        EndpointValueType::Number,
        0.8,
        0.05,
        5.0,
    ),
    (
        "parameters.generation_parameters.min_p",
        EndpointValueType::Number,
        0.05,
        0.0,
        1.0,
    ),
    (
        "parameters.generation_parameters.top_p",
        EndpointValueType::Number,
        1.0,
        0.0,
        1.0,
    ),
    (
        "parameters.generation_parameters.repetition_penalty",
        EndpointValueType::Number,
        1.2,
        1.0,
        2.0,
    ),
    (
        "parameters.seed",
        EndpointValueType::Integer,
        7.0,
        0.0,
        u32::MAX as f64,
    ),
];
const CHATTERBOX_REQUIRED_SIDECARS: &[(&str, &str)] = &[
    ("chatterbox_voice_encoder", "ve.safetensors"),
    ("chatterbox_s3gen", "s3gen.safetensors"),
    ("chatterbox_tokenizer", "tokenizer.json"),
    ("chatterbox_default_conditionals", "conds.pt"),
];
const NEEDLE_MODEL_REPO: &str = "Cactus-Compute/needle";
const NEEDLE_MODEL_REVISION: &str = "5f89b4307696d669c3df1d38ae057e6e1728b107";
const NEEDLE_CODE_REPO: &str = "Cactus-Compute/needle-hf";
const NEEDLE_CODE_REVISION: &str = "ffd0d081401257fee31150d30c494b2f98910fc0";
const NEEDLE_PRIMARY_PATH: &str = "model.safetensors";
const NEEDLE_REQUIRED_SIDECARS: &[(&str, &str, &str, &str)] = &[
    (
        "needle_config",
        "config.json",
        NEEDLE_MODEL_REPO,
        NEEDLE_MODEL_REVISION,
    ),
    (
        "needle_special_tokens",
        "special_tokens_map.json",
        NEEDLE_MODEL_REPO,
        NEEDLE_MODEL_REVISION,
    ),
    (
        "needle_tokenizer_model",
        "tokenizer.model",
        NEEDLE_MODEL_REPO,
        NEEDLE_MODEL_REVISION,
    ),
    (
        "needle_tokenizer_config",
        "tokenizer_config.json",
        NEEDLE_MODEL_REPO,
        NEEDLE_MODEL_REVISION,
    ),
    (
        "needle_configuration_code",
        "configuration_needle.py",
        NEEDLE_CODE_REPO,
        NEEDLE_CODE_REVISION,
    ),
    (
        "needle_modeling_code",
        "modeling_needle.py",
        NEEDLE_CODE_REPO,
        NEEDLE_CODE_REVISION,
    ),
    (
        "needle_tokenization_code",
        "tokenization_needle.py",
        NEEDLE_CODE_REPO,
        NEEDLE_CODE_REVISION,
    ),
];

fn source_binds_huggingface(source: &SourceRef, repo: &str, revision: &str) -> bool {
    source.kind == "huggingface" && source.repo == repo && source.revision == revision
}

fn validate_needle_artifact(
    model_id: &str,
    name: &str,
    artifact: &CatalogArtifact,
    errors: &mut Vec<String>,
) {
    if artifact.path != NEEDLE_PRIMARY_PATH {
        errors.push(format!(
            "{model_id}/{name} Needle primary artifact must use path {NEEDLE_PRIMARY_PATH}, got {}",
            artifact.path
        ));
    }

    let mirrored = artifact.upstream_source.is_some();
    if mirrored {
        if !artifact.upstream_source.as_ref().is_some_and(|source| {
            source_binds_huggingface(source, NEEDLE_MODEL_REPO, NEEDLE_MODEL_REVISION)
        }) {
            errors.push(format!(
                "{model_id}/{name} mirrored Needle primary artifact must bind upstream {NEEDLE_MODEL_REPO}@{NEEDLE_MODEL_REVISION}"
            ));
        }
    } else if !source_binds_huggingface(&artifact.source, NEEDLE_MODEL_REPO, NEEDLE_MODEL_REVISION)
    {
        errors.push(format!(
            "{model_id}/{name} direct Needle primary artifact must use {NEEDLE_MODEL_REPO}@{NEEDLE_MODEL_REVISION}"
        ));
    }

    for (required, expected_path, expected_repo, expected_revision) in NEEDLE_REQUIRED_SIDECARS {
        match artifact.sidecars.get(*required) {
            Some(sidecar) => {
                let valid_provenance = if mirrored {
                    sidecar.source == artifact.source
                        && sidecar.upstream_source.as_ref().is_some_and(|source| {
                            source_binds_huggingface(source, expected_repo, expected_revision)
                        })
                } else {
                    sidecar.upstream_source.is_none()
                        && source_binds_huggingface(
                            &sidecar.source,
                            expected_repo,
                            expected_revision,
                        )
                };
                if sidecar.path != *expected_path || !valid_provenance {
                    let mode = if mirrored { "mirrored" } else { "direct" };
                    errors.push(format!(
                        "{model_id}/{name} {mode} Needle sidecar {required} must use path {expected_path} and bind {expected_repo}@{expected_revision}"
                    ));
                }
            }
            None => errors.push(format!(
                "{model_id}/{name} Needle artifact needs sidecar {required}"
            )),
        }
    }

    let required = NEEDLE_REQUIRED_SIDECARS
        .iter()
        .map(|(sidecar, _, _, _)| *sidecar)
        .collect::<BTreeSet<_>>();
    for sidecar_name in artifact.sidecars.keys() {
        if !required.contains(sidecar_name.as_str()) {
            errors.push(format!(
                "{model_id}/{name} Needle artifact has unapproved sidecar {sidecar_name}"
            ));
        }
    }
}

fn vllm_kv_cache_expected_bits(dtype: &str) -> Option<u8> {
    match dtype {
        "float16" | "bfloat16" => Some(16),
        "fp8"
        | "fp8_e4m3"
        | "fp8_e5m2"
        | "fp8_inc"
        | "fp8_ds_mla"
        | "int8_per_token_head"
        | "fp8_per_token_head" => Some(8),
        "nvfp4" | "turboquant_4bit_nc" => Some(4),
        "turboquant_3bit_nc" => Some(3),
        // A signed profile must name one exact storage width. Runtime-selected
        // `auto` and mixed-width TurboQuant layouts cannot be represented by
        // CatalogKvCacheProfile::bits without making its memory claim ambiguous.
        _ => None,
    }
}

fn validate_artifact_sidecar(
    model_id: &str,
    artifact_name: &str,
    tier: &str,
    sidecar_name: &str,
    sidecar: &CatalogArtifactSidecar,
    errors: &mut Vec<String>,
) {
    if !is_safe_huggingface_path_segment(sidecar_name) {
        errors.push(format!(
            "{model_id}/{artifact_name} sidecar name {sidecar_name} must be a safe path segment"
        ));
    }
    validate_source(
        model_id,
        &format!("artifacts.{artifact_name}.sidecars.{sidecar_name}.source"),
        &sidecar.source,
        errors,
    );
    if let Some(upstream_source) = &sidecar.upstream_source {
        validate_source(
            model_id,
            &format!("artifacts.{artifact_name}.sidecars.{sidecar_name}.upstream_source"),
            upstream_source,
            errors,
        );
    }
    if sidecar.path.trim().is_empty() {
        errors.push(format!(
            "{model_id}/{artifact_name} sidecar {sidecar_name} path is required"
        ));
    } else {
        errors.extend(
            validate_huggingface_path(
                model_id,
                &format!("artifacts.{artifact_name}.sidecars.{sidecar_name}.path"),
                &sidecar.path,
            )
            .err()
            .unwrap_or_default(),
        );
    }
    if !is_hex_len(&sidecar.artifact_root, 64) {
        errors.push(format!(
            "{model_id}/{artifact_name} sidecar {sidecar_name} artifact_root must be 32-byte hex"
        ));
    }
    if sidecar.artifact_root_kind.trim().is_empty() {
        errors.push(format!(
            "{model_id}/{artifact_name} sidecar {sidecar_name} artifact_root_kind is required"
        ));
    }
    if tier == "launch" && sidecar.artifact_root_kind != "blake3_merkle_v1" {
        errors.push(format!(
            "{model_id}/{artifact_name} launch sidecar {sidecar_name} artifact_root_kind must be blake3_merkle_v1"
        ));
    }
    if sidecar.weights_bytes == 0 {
        errors.push(format!(
            "{model_id}/{artifact_name} sidecar {sidecar_name} weights_bytes must be positive"
        ));
    }
    if !is_hex_len(&sidecar.source_sha256, 64) {
        errors.push(format!(
            "{model_id}/{artifact_name} sidecar {sidecar_name} source_sha256 must be 32-byte hex"
        ));
    }
}

fn validate_source(model_id: &str, label: &str, source: &SourceRef, errors: &mut Vec<String>) {
    errors.extend(
        validate_huggingface_source(model_id, label, source)
            .err()
            .unwrap_or_default(),
    );
}

fn validate_huggingface_source(
    model_id: &str,
    label: &str,
    source: &SourceRef,
) -> std::result::Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if source.kind != "huggingface" {
        errors.push(format!("{model_id} {label}.kind must be huggingface"));
    }
    if !is_safe_huggingface_repo(&source.repo) {
        errors.push(format!(
            "{model_id} {label}.repo must be a safe namespace/name repo id"
        ));
    }
    if !is_hex_len(&source.revision, 40) {
        errors.push(format!(
            "{model_id} {label}.revision must be a 20-byte git commit hex"
        ));
    }
    let _ = &source.publisher_key;
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn validate_huggingface_path(
    model_id: &str,
    label: &str,
    path: &str,
) -> std::result::Result<(), Vec<String>> {
    if is_safe_huggingface_path(path) {
        Ok(())
    } else {
        Err(vec![format!(
            "{model_id} {label} must be a relative Hugging Face artifact path without traversal or URL syntax"
        )])
    }
}

fn is_safe_huggingface_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let Some(namespace) = parts.next() else {
        return false;
    };
    let Some(name) = parts.next() else {
        return false;
    };
    parts.next().is_none()
        && is_safe_huggingface_component(namespace)
        && is_safe_huggingface_component(name)
}

fn is_safe_huggingface_component(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 96
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && !matches!(bytes.first(), Some(b'-' | b'.'))
        && !matches!(bytes.last(), Some(b'-' | b'.'))
        && !value.contains("..")
        && !value.contains("--")
}

fn is_safe_huggingface_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.starts_with('\\')
        && !path.contains('\\')
        && !path.contains('?')
        && !path.contains('#')
        && !path.contains('%')
        && !path.bytes().any(|byte| byte.is_ascii_control())
        && path.split('/').all(is_safe_huggingface_path_segment)
}

fn is_safe_huggingface_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+'))
}

fn validate_canary_set(canaries_dir: &Path, set_id: &str, errors: &mut Vec<String>) {
    let path = canaries_dir.join(format!("{set_id}.json"));
    match fs::read_to_string(&path)
        .with_context(|| format!("reading canary set {}", path.display()))
        .and_then(|text| {
            serde_json::from_str::<CanarySet>(&text)
                .with_context(|| format!("parsing canary set {}", path.display()))
        }) {
        Ok(canary) => validate_canary_set_contents(&canary, set_id, errors),
        Err(err) => errors.push(err.to_string()),
    }
}

fn validate_canary_set_contents(canary: &CanarySet, set_id: &str, errors: &mut Vec<String>) {
    if canary.set_id != set_id {
        errors.push(format!(
            "canary set file {} declares {}",
            set_id, canary.set_id
        ));
    }
    if canary.prompts.is_empty() {
        errors.push(format!("canary set {set_id} has no prompts"));
    }
    let mut prompt_ids = BTreeSet::new();
    for prompt in &canary.prompts {
        if prompt.id.trim().is_empty() {
            errors.push(format!("canary set {set_id} has an empty prompt id"));
        } else if !prompt_ids.insert(prompt.id.as_str()) {
            errors.push(format!(
                "canary set {set_id} duplicates prompt id {}",
                prompt.id
            ));
        }
        if prompt.max_tokens == Some(0) {
            errors.push(format!(
                "canary prompt {} in {set_id} must use positive max_tokens",
                prompt.id
            ));
        }
        if prompt
            .temperature
            .is_some_and(|value| !value.is_finite() || !(0.0..=2.0).contains(&value))
        {
            errors.push(format!(
                "canary prompt {} in {set_id} has invalid temperature",
                prompt.id
            ));
        }
        if prompt
            .top_p
            .is_some_and(|value| !value.is_finite() || value <= 0.0 || value > 1.0)
        {
            errors.push(format!(
                "canary prompt {} in {set_id} has invalid top_p",
                prompt.id
            ));
        }
        if prompt
            .top_k
            .is_some_and(|value| !(0..=1_000_000).contains(&value))
        {
            errors.push(format!(
                "canary prompt {} in {set_id} has invalid top_k",
                prompt.id
            ));
        }
        if prompt
            .min_p
            .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            errors.push(format!(
                "canary prompt {} in {set_id} has invalid min_p",
                prompt.id
            ));
        }
        if prompt
            .repeat_penalty
            .is_some_and(|value| !value.is_finite() || value <= 0.0 || value > 10.0)
        {
            errors.push(format!(
                "canary prompt {} in {set_id} has invalid repeat_penalty",
                prompt.id
            ));
        }
        if prompt
            .frequency_penalty
            .is_some_and(|value| !value.is_finite() || !(-2.0..=2.0).contains(&value))
        {
            errors.push(format!(
                "canary prompt {} in {set_id} has invalid frequency_penalty",
                prompt.id
            ));
        }
        if prompt
            .presence_penalty
            .is_some_and(|value| !value.is_finite() || !(-2.0..=2.0).contains(&value))
        {
            errors.push(format!(
                "canary prompt {} in {set_id} has invalid presence_penalty",
                prompt.id
            ));
        }
        if prompt.temperature.is_some_and(|value| value > 0.0) && prompt.seed.is_none() {
            errors.push(format!(
                "canary prompt {} in {set_id} must pin seed when temperature is non-zero",
                prompt.id
            ));
        }
        if prompt.seed.is_some_and(|seed| seed > u64::from(u32::MAX)) {
            errors.push(format!(
                "canary prompt {} in {set_id} seed exceeds u32",
                prompt.id
            ));
        }
    }
}

fn validate_model_canary_modality_coverage(
    canaries_dir: &Path,
    model: &CatalogModel,
    errors: &mut Vec<String>,
) {
    let path = canaries_dir.join(format!("{}.json", model.canary.set_id));
    let canary = match fs::read_to_string(&path)
        .with_context(|| format!("reading canary set {}", path.display()))
        .and_then(|text| {
            serde_json::from_str::<CanarySet>(&text)
                .with_context(|| format!("parsing canary set {}", path.display()))
        }) {
        Ok(canary) => canary,
        Err(_) => return,
    };
    validate_canary_modality_coverage(&canary, model, errors);
}

fn validate_canary_modality_coverage(
    canary: &CanarySet,
    model: &CatalogModel,
    errors: &mut Vec<String>,
) {
    let mut covered = BTreeSet::new();
    for prompt in &canary.prompts {
        covered.extend(canary_prompt_modalities(model, prompt));
    }
    for modality in &model.adapter.modality_set {
        if !covered.contains(modality.as_str()) {
            errors.push(format!(
                "{} served modality {} has no functional prompt in canary set {} using {}",
                model.model_id, modality, model.canary.set_id, model.canary.verification_method
            ));
        }
    }
}

fn canary_prompt_modalities<'a>(
    model: &'a CatalogModel,
    prompt: &'a CanarySetPrompt,
) -> BTreeSet<&'a str> {
    let mut modalities = BTreeSet::new();
    match model.canary.verification_method.as_str() {
        VERIFICATION_TOKEN_FINGERPRINT => {
            if !prompt.messages.is_empty() {
                modalities.insert("text");
            }
            for message in &prompt.messages {
                for part in message
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    match part.get("type").and_then(Value::as_str) {
                        Some("image_url") => {
                            modalities.insert("image");
                        }
                        Some("input_audio") => {
                            modalities.insert("audio");
                        }
                        Some("video") | Some("video_url") | Some("input_video") => {
                            modalities.insert("video");
                        }
                        _ => {}
                    }
                }
            }
        }
        VERIFICATION_SEED_PERCEPTUAL_HASH if prompt.prompt.is_some() => {
            modalities.insert("image");
        }
        VERIFICATION_EMBEDDING_COSINE if prompt.input.is_some() || prompt.prompt.is_some() => {
            modalities.insert("embedding");
        }
        VERIFICATION_TRANSCRIPT_MATCH if prompt.audio_b64.is_some() => {
            modalities.insert("audio");
            modalities.insert("text");
        }
        VERIFICATION_AUDIO_FINGERPRINT if prompt.input.is_some() || prompt.prompt.is_some() => {
            modalities.insert("audio");
        }
        VERIFICATION_VIDEO_AV_FINGERPRINT => {
            modalities.insert("video");
            modalities.insert("audio");
            if contains_conditioning_image(&Value::Object(
                prompt.endpoint_attributes.clone().into_iter().collect(),
            )) {
                modalities.insert("image");
            }
        }
        VERIFICATION_DECISION_FINGERPRINT
            if prompt.endpoint_attributes.contains_key("state")
                && prompt.endpoint_attributes.contains_key("questions") =>
        {
            modalities.insert("text");
        }
        VERIFICATION_SEED_PERCEPTUAL_HASH
            if model.model_class == MODEL_CLASS_WORKFLOW
                && prompt.endpoint_attributes.contains_key("workflow") =>
        {
            for modality in &model.caps.output_modalities {
                if !modality.trim().is_empty() {
                    modalities.insert(modality.as_str());
                }
            }
            if let Some(modality) = model.caps.output_modality.as_deref() {
                if !modality.trim().is_empty() {
                    modalities.insert(modality);
                }
            }
        }
        _ => {}
    }
    modalities
}

fn contains_conditioning_image(value: &Value) -> bool {
    const IMAGE_FIELDS: &[&str] = &[
        "input_reference",
        "input_image",
        "conditioning_image",
        "init_image",
        "image",
    ];

    match value {
        Value::Object(object) => object.iter().any(|(field, value)| {
            (IMAGE_FIELDS.contains(&field.as_str()) && !value.is_null())
                || contains_conditioning_image(value)
        }),
        Value::Array(values) => values.iter().any(contains_conditioning_image),
        _ => false,
    }
}

fn run_download_checks(
    catalog: &CatalogDocument,
    hf_token_file: Option<&Path>,
) -> Result<Vec<DownloadCheckReport>> {
    let token = read_hf_token(hf_token_file)?;
    let mut reports = Vec::new();
    for model in &catalog.models {
        for (artifact_name, artifact) in &model.artifacts {
            if !artifact.download_check {
                continue;
            }
            let ok = check_hf_artifact(
                &artifact.source.repo,
                &artifact.source.revision,
                &artifact.path,
                &token,
            )
            .with_context(|| {
                format!(
                    "checking download for {} {} from {}",
                    model.model_id, artifact_name, artifact.source.repo
                )
            })?;
            reports.push(DownloadCheckReport {
                model_id: model.model_id.clone(),
                artifact: artifact_name.clone(),
                repo: artifact.source.repo.clone(),
                revision: artifact.source.revision.clone(),
                path: artifact.path.clone(),
                ok,
            });
        }
    }
    if reports.is_empty() {
        bail!("no artifacts in the catalog are marked download_check=true");
    }
    Ok(reports)
}

fn run_source_checks(
    catalog: &CatalogDocument,
    hf_token_file: Option<&Path>,
    launch_only: bool,
) -> Result<Vec<SourceCheckReport>> {
    let token = read_hf_token(hf_token_file)?;
    let mut reports = Vec::new();
    for model in &catalog.models {
        if launch_only && model.tier != "launch" {
            continue;
        }
        for (artifact_name, artifact) in &model.artifacts {
            reports.push(source_check_report(
                model.model_id.clone(),
                artifact_name,
                &artifact.source,
                &artifact.path,
                &artifact.artifact_root_kind,
                artifact.source_sha256.clone(),
                if model.tier == "launch" {
                    launch_source_metadata_errors(model, artifact_name, artifact)
                } else {
                    Vec::new()
                },
                &token,
            )?);
            for (sidecar_name, sidecar) in &artifact.sidecars {
                let label = format!("{artifact_name}.sidecar.{sidecar_name}");
                reports.push(source_check_report(
                    model.model_id.clone(),
                    &label,
                    &sidecar.source,
                    &sidecar.path,
                    &sidecar.artifact_root_kind,
                    Some(sidecar.source_sha256.clone()),
                    if model.tier == "launch" {
                        launch_sidecar_metadata_errors(model, artifact_name, sidecar_name, sidecar)
                    } else {
                        Vec::new()
                    },
                    &token,
                )?);
            }
        }
    }
    if reports.is_empty() {
        bail!(
            "no {}artifacts in the catalog to source-check",
            if launch_only { "launch " } else { "" }
        );
    }
    Ok(reports)
}

fn source_check_report(
    model_id: String,
    artifact_label: &str,
    source: &SourceRef,
    path: &str,
    artifact_root_kind: &str,
    source_sha256: Option<String>,
    metadata_errors: Vec<String>,
    token: &str,
) -> Result<SourceCheckReport> {
    let url = huggingface_resolve_url(source, path)?;
    let check = check_hf_artifact_head(&source.repo, &source.revision, path, token);
    let (status, ok, error) = match check {
        Ok(status) => (
            Some(status),
            source_status_ok(status) && metadata_errors.is_empty(),
            None,
        ),
        Err(err) => (None, false, Some(err.to_string())),
    };
    Ok(SourceCheckReport {
        model_id,
        artifact: artifact_label.to_owned(),
        repo: source.repo.clone(),
        revision: source.revision.clone(),
        path: path.to_owned(),
        url,
        artifact_root_kind: artifact_root_kind.to_owned(),
        source_sha256,
        status,
        ok,
        error,
        metadata_errors,
    })
}

fn launch_source_metadata_errors(
    model: &CatalogModel,
    artifact_name: &str,
    artifact: &CatalogArtifact,
) -> Vec<String> {
    let mut errors = Vec::new();
    if artifact.artifact_root_kind != "blake3_merkle_v1" {
        errors.push(format!(
            "{} / {} artifact_root_kind must be blake3_merkle_v1 for launch calibration, got {}",
            model.model_id, artifact_name, artifact.artifact_root_kind
        ));
    }
    match artifact.source_sha256.as_deref() {
        Some(value) if is_hex_len(value, 64) => {}
        Some(value) => errors.push(format!(
            "{} / {} source_sha256 must be 32-byte hex for launch calibration, got {}",
            model.model_id, artifact_name, value
        )),
        None => errors.push(format!(
            "{} / {} source_sha256 is required before launch calibration",
            model.model_id, artifact_name
        )),
    }
    errors
}

fn launch_sidecar_metadata_errors(
    model: &CatalogModel,
    artifact_name: &str,
    sidecar_name: &str,
    sidecar: &CatalogArtifactSidecar,
) -> Vec<String> {
    let mut errors = Vec::new();
    if sidecar.artifact_root_kind != "blake3_merkle_v1" {
        errors.push(format!(
            "{} / {} sidecar {} artifact_root_kind must be blake3_merkle_v1 for launch calibration, got {}",
            model.model_id, artifact_name, sidecar_name, sidecar.artifact_root_kind
        ));
    }
    if !is_hex_len(&sidecar.source_sha256, 64) {
        errors.push(format!(
            "{} / {} sidecar {} source_sha256 must be 32-byte hex for launch calibration, got {}",
            model.model_id, artifact_name, sidecar_name, sidecar.source_sha256
        ));
    }
    errors
}

fn read_hf_token(path: Option<&Path>) -> Result<String> {
    if let Some(path) = path {
        return fs::read_to_string(path)
            .with_context(|| format!("reading HF token file {}", path.display()))
            .map(|value| value.trim().to_owned());
    }
    if let Ok(token) = std::env::var("HF_TOKEN") {
        let token = token.trim().to_owned();
        if !token.is_empty() {
            return Ok(token);
        }
    }
    bail!("set HF_TOKEN or pass --hf-token-file for catalog source/download checks")
}

fn check_hf_artifact(repo: &str, revision: &str, path: &str, token: &str) -> Result<bool> {
    let url = format!("https://huggingface.co/{repo}/resolve/{revision}/{path}");
    let config = format!(
        concat!(
            "fail\n",
            "silent\n",
            "show-error\n",
            "location\n",
            "range = \"0-0\"\n",
            "output = \"/dev/null\"\n",
            "url = \"{}\"\n",
            "header = \"Authorization: Bearer {}\"\n"
        ),
        curl_config_escape(&url),
        curl_config_escape(token)
    );
    let mut child = Command::new("curl")
        .arg("-K")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning curl for Hugging Face download check")?;
    {
        let stdin = child.stdin.as_mut().context("opening curl stdin")?;
        stdin
            .write_all(config.as_bytes())
            .context("writing curl config")?;
    }
    let output = child.wait_with_output().context("waiting for curl")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("curl failed: {}", stderr.trim());
    }
    Ok(true)
}

fn check_hf_artifact_head(repo: &str, revision: &str, path: &str, token: &str) -> Result<u16> {
    let url = format!("https://huggingface.co/{repo}/resolve/{revision}/{path}");
    let config = format!(
        concat!(
            "silent\n",
            "show-error\n",
            "location\n",
            "head\n",
            "output = \"/dev/null\"\n",
            "write-out = \"%{{http_code}}\"\n",
            "url = \"{}\"\n",
            "header = \"Authorization: Bearer {}\"\n"
        ),
        curl_config_escape(&url),
        curl_config_escape(token)
    );
    let mut child = Command::new("curl")
        .arg("-K")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning curl for Hugging Face source check")?;
    {
        let stdin = child.stdin.as_mut().context("opening curl stdin")?;
        stdin
            .write_all(config.as_bytes())
            .context("writing curl config")?;
    }
    let output = child.wait_with_output().context("waiting for curl")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("curl failed: {}", stderr.trim());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let status = stdout
        .trim()
        .parse::<u16>()
        .with_context(|| format!("parsing curl HTTP status {}", stdout.trim()))?;
    Ok(status)
}

fn curl_config_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn source_status_ok(status: u16) -> bool {
    (200..400).contains(&status)
}

fn is_hex_len(value: &str, len: usize) -> bool {
    value.len() == len && value.as_bytes().iter().all(u8::is_ascii_hexdigit)
}

fn is_lower_hex_len(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn hex_to_array<const N: usize>(value: &str) -> Result<[u8; N]> {
    let bytes = hex_to_vec(value)?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected {} bytes of hex", N))
}

fn hex_to_vec(value: &str) -> Result<Vec<u8>> {
    if value.len() % 2 != 0 || !value.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        bail!("invalid hex");
    }
    let mut out = Vec::with_capacity(value.len() / 2);
    for pair in value.as_bytes().chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => bail!("invalid hex"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer;

    fn repository_catalog() -> CatalogDocument {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog/models.json");
        let bytes = fs::read(&path)
            .unwrap_or_else(|err| panic!("reading repository catalog {}: {err}", path.display()));
        serde_json::from_slice(&bytes).expect("repository catalog must parse")
    }

    #[test]
    fn catalog_extension_signature_covers_wire_bytes_while_reader_views_differ() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog/models.json");
        let mut wire: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let legacy_count = wire["models"].as_array().unwrap().len();
        let mut next_model = wire["models"][0].clone();
        next_model["model_id"] = serde_json::json!("fixture/next");
        next_model["min_app_version"] = serde_json::json!("0.2.317");
        for (index, artifact) in next_model["artifacts"].as_object_mut().unwrap().values_mut().enumerate() {
            artifact["artifact_root"] = serde_json::json!(format!("{index:064x}"));
        }
        wire["model_extensions"] = serde_json::json!({"schema_version":1,
            "versions":{"0.2.317":{"models":[next_model]}}});
        let raw = serde_json::to_vec_pretty(&wire).unwrap();
        let fixture_key = ed25519_dalek::SigningKey::from_bytes(&[0x51; 32]);
        let signature = CatalogSignature {
            schema_version: 1,
            alg: "ed25519".to_owned(),
            signed_path: "catalog/models.json".to_owned(),
            key_id: "fixture".to_owned(),
            public_key: hex_string(&fixture_key.verifying_key().to_bytes()),
            blake3: blake3::hash(&raw).to_hex().to_string(),
            sig: hex_string(&fixture_key.sign(&raw).to_bytes()),
        };
        verify_signature_bytes(&raw, &signature).unwrap();
        for version in [semver::Version::new(0, 2, 315), semver::Version::new(0, 2, 316)] {
            let view = decode_document(&raw, Some(&version)).unwrap();
            assert_eq!(view.models.len(), legacy_count);
            assert_eq!(view.deferred_model_versions["fixture/next"], "0.2.317");
        }
        let legacy: CatalogDocument = serde_json::from_slice(&raw).unwrap();
        let legacy_artifacts: usize = legacy.models.iter().map(|model| model.artifacts.len()).sum();
        let (view, counts) = decode_document_with_anchor_counts(
            &raw, Some(&semver::Version::new(0, 2, 317)),
        ).unwrap();
        assert_eq!(counts, (legacy_count, legacy_artifacts));
        assert_eq!(decode_document_with_anchor_counts(&raw, None).unwrap().1, counts);
        assert_eq!(view.models.len(), legacy_count + 1);
        assert!(view.deferred_model_versions.is_empty());
        let projected = mayhem_proto::project_catalog_models(wire, None).unwrap();
        assert!(verify_signature_bytes(&serde_json::to_vec_pretty(&projected).unwrap(), &signature).is_err());
    }

    #[test]
    fn reasoning_history_contracts_declare_supported_message_fields() {
        let catalog = repository_catalog();
        let model = catalog
            .models
            .iter()
            .find(|model| model.model_id == "Qwen/Qwen3.8-27B")
            .expect("Qwen 3.8 catalog model");
        let mut contract = model
            .adapter
            .endpoint_families
            .iter()
            .find(|contract| contract.family == mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS)
            .expect("Qwen 3.8 chat contract")
            .clone();

        let mut errors = Vec::new();
        validate_reasoning_history_contract(model, &contract, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");

        contract
            .request_attributes
            .retain(|path| path != "messages.reasoning_content");
        errors.clear();
        validate_reasoning_history_contract(model, &contract, &mut errors);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("omits messages.reasoning_content"));

        let mut legacy_model = model.clone();
        legacy_model.min_app_version = Some("0.2.165".to_owned());
        errors.clear();
        validate_reasoning_history_contract(&legacy_model, &contract, &mut errors);
        assert!(
            errors.is_empty(),
            "the new guard must not invalidate an older signed catalog: {errors:?}"
        );
    }

    fn catalog_with_valid_generation_execution_profile() -> (CatalogDocument, String) {
        let mut catalog = repository_catalog();
        catalog.generation_execution_profiles.clear();
        let artifact_root = catalog
            .models
            .iter()
            .flat_map(|model| model.artifacts.values())
            .find(|artifact| artifact.engine == "vllm")
            .expect("repository catalog must contain a vLLM artifact")
            .artifact_root
            .clone();
        catalog.generation_execution_profiles.insert(
            artifact_root.clone(),
            CatalogGenerationExecutionProfile {
                schema_version: 1,
                engine: "vllm".to_owned(),
                independent_dispatch: true,
                max_concurrent: None,
                request_modalities: vec![vec!["text".to_owned()]],
                topology: None,
                proof_sha256: "a".repeat(64),
            },
        );
        (catalog, artifact_root)
    }

    fn catalog_with_valid_vllm_execution_profile() -> (CatalogDocument, String) {
        let mut catalog = repository_catalog();
        catalog.vllm_execution_profiles.clear();

        let mut root_counts = BTreeMap::<String, usize>::new();
        for artifact in catalog
            .models
            .iter()
            .flat_map(|model| model.artifacts.values())
        {
            *root_counts
                .entry(artifact.artifact_root.clone())
                .or_default() += 1;
        }
        let artifact_root = catalog
            .models
            .iter()
            .flat_map(|model| model.artifacts.values())
            .find(|artifact| {
                artifact.engine == "vllm"
                    && root_counts.get(&artifact.artifact_root).copied() == Some(1)
            })
            .expect("repository catalog must contain a uniquely rooted vLLM artifact")
            .artifact_root
            .clone();
        catalog.vllm_execution_profiles.insert(
            artifact_root.clone(),
            CatalogVllmExecutionProfile {
                schema_version: 1,
                engine: "vllm".to_owned(),
                runtime: None,
                enforce_eager: false,
                compilation_mode: None,
                cudagraph_mode: None,
                linear_backend: "auto".to_owned(),
                moe_backend: "cutlass".to_owned(),
                speculative_decoding: None,
                proof_sha256: "b".repeat(64),
            },
        );
        (catalog, artifact_root)
    }

    fn test_video_av_fingerprint() -> String {
        let encoded = serde_json::to_vec(&serde_json::json!({
            "width": 512,
            "height": 320,
            "frame_count": 9,
            "fps_milli": 8000,
            "video_duration_ms": 1125,
            "audio_duration_ms": 1125,
            "frame_hashes": ["0f".repeat(32), "0f".repeat(32)],
            "audio_fingerprint": format!("audiospec-v1:1125:{}", "01".repeat(256)),
        }))
        .unwrap();
        format!("videoav-v1:{}", hex_string(&encoded))
    }

    #[test]
    fn signature_verification_rejects_tampering() {
        let signing_key = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let bytes = br#"{"schema_version":1}"#;
        let sig = signing_key.sign(bytes);
        let public_key = hex_string(&signing_key.verifying_key().to_bytes());
        let signature = CatalogSignature {
            schema_version: 1,
            alg: "ed25519".to_owned(),
            signed_path: "catalog/models.json".to_owned(),
            key_id: "test".to_owned(),
            public_key,
            blake3: blake3::hash(bytes).to_hex().to_string(),
            sig: hex_string(&sig.to_bytes()),
        };

        verify_signature_bytes(bytes, &signature).unwrap();
        assert!(verify_signature_bytes(br#"{"schema_version":2}"#, &signature).is_err());
    }

    #[test]
    fn signature_verification_rejects_low_order_forgery() {
        let mut weak_key = [0_u8; 32];
        weak_key[0] = 1;
        let mut weak_signature = [0_u8; 64];
        weak_signature[0] = 1;
        let bytes = br#"{"schema_version":1}"#;
        let signature = CatalogSignature {
            schema_version: 1,
            alg: "ed25519".to_owned(),
            signed_path: "catalog/models.json".to_owned(),
            key_id: "test".to_owned(),
            public_key: hex_string(&weak_key),
            blake3: blake3::hash(bytes).to_hex().to_string(),
            sig: hex_string(&weak_signature),
        };

        verify_signature_bytes(bytes, &signature)
            .expect_err("low-order catalog signature forgery must fail strict verification");
    }

    #[test]
    fn hex_parser_rejects_bad_input() {
        assert_eq!(hex_to_vec("00ff").unwrap(), vec![0, 255]);
        assert!(hex_to_vec("0").is_err());
        assert!(hex_to_vec("zz").is_err());
    }

    #[test]
    fn catalog_without_generation_or_vllm_execution_profiles_remains_compatible() {
        let catalog: CatalogDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "catalog_id": "legacy",
            "generated_at": "2026-09-02T00:00:00Z",
            "models": [],
            "future_top_level_field": {"ignored": true}
        }))
        .expect("legacy catalog must parse while retaining top-level extensibility");

        assert!(catalog.generation_execution_profiles.is_empty());
        assert!(catalog.vllm_execution_profiles.is_empty());
        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn generation_execution_profile_accepts_one_exact_bound_vllm_artifact() {
        let (catalog, artifact_root) = catalog_with_valid_generation_execution_profile();

        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");
        assert_eq!(
            catalog
                .generation_execution_profile(&artifact_root)
                .expect("profile must resolve")
                .request_modalities,
            vec![vec!["text".to_owned()]]
        );
    }

    #[test]
    fn generation_execution_profile_accepts_embedding_dispatch_for_bound_embedding_model() {
        let (mut catalog, artifact_root) = catalog_with_valid_generation_execution_profile();
        let model = catalog
            .models
            .iter_mut()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == artifact_root)
            })
            .expect("bound model");
        model.model_class = MODEL_CLASS_EMBEDDING.to_owned();
        model.adapter.modality_set = vec!["embedding".to_owned()];
        catalog
            .generation_execution_profiles
            .get_mut(&artifact_root)
            .expect("profile")
            .request_modalities = vec![vec!["embedding".to_owned()]];

        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn generation_execution_profile_absent_topology_preserves_serialized_bytes() {
        let legacy = format!(
            r#"{{"schema_version":1,"engine":"vllm","independent_dispatch":true,"request_modalities":[["text"]],"proof_sha256":"{}"}}"#,
            "a".repeat(64)
        );
        let profile: CatalogGenerationExecutionProfile = serde_json::from_str(&legacy).unwrap();
        assert_eq!(profile.topology, None);
        assert_eq!(serde_json::to_string(&profile).unwrap(), legacy);
    }

    #[test]
    fn generation_execution_profile_root_topology_rejects_only_isolated_workers() {
        let (mut catalog, root) = catalog_with_valid_generation_execution_profile();
        for topology in [
            None,
            Some(mayhem_proto::GenerationExecutionTopology::SharedWorker),
        ] {
            catalog
                .generation_execution_profiles
                .get_mut(&root)
                .unwrap()
                .topology = topology;
            let mut errors = Vec::new();
            validate_catalog(&catalog, &mut errors);
            assert!(errors.is_empty(), "{topology:?}: {errors:#?}");
        }
        catalog
            .generation_execution_profiles
            .get_mut(&root)
            .unwrap()
            .topology = Some(mayhem_proto::GenerationExecutionTopology::IsolatedWorkers);
        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(errors[0].contains("isolated_workers requires an authenticated execution mode"));
    }

    #[test]
    fn generation_execution_profile_topology_rejects_unknown_values_in_root_and_mode() {
        let (catalog, root, _) = catalog_with_optional_vllm_mode();
        let mode =
            serde_json::to_value(catalog.execution_mode(&root, "throughput").unwrap()).unwrap();
        for value in [
            serde_json::json!("unknown"),
            serde_json::json!("IsolatedWorkers"),
            serde_json::json!(false),
            serde_json::json!(2),
        ] {
            let mut invalid_mode = mode.clone();
            invalid_mode["generation_execution_profile"]["topology"] = value;
            let invalid_root = serde_json::json!({
                "schema_version": 1,
                "catalog_id": "strict-topology",
                "generated_at": "now",
                "generation_execution_profiles": {
                    (root.clone()): invalid_mode["generation_execution_profile"].clone(),
                },
                "models": [],
            });
            assert!(serde_json::from_value::<CatalogDocument>(invalid_root).is_err());
            assert!(serde_json::from_value::<CatalogExecutionMode>(invalid_mode).is_err());
        }
    }

    #[test]
    fn generation_execution_profile_rejects_invalid_fixed_fields() {
        let (mut catalog, artifact_root) = catalog_with_valid_generation_execution_profile();
        let profile = catalog
            .generation_execution_profiles
            .get_mut(&artifact_root)
            .expect("profile");
        profile.schema_version = 2;
        profile.engine = "llama.cpp".to_owned();
        profile.independent_dispatch = false;
        profile.proof_sha256 = "A".repeat(64);

        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("schema_version must be 1")));
        assert!(errors
            .iter()
            .any(|error| error.contains("engine must be vllm")));
        assert!(errors
            .iter()
            .any(|error| error.contains("does not match bound artifact engine")));
        assert!(errors
            .iter()
            .any(|error| error.contains("independent_dispatch must be true")));
        assert!(errors
            .iter()
            .any(|error| error.contains("proof_sha256 must be exact lowercase")));
    }

    #[test]
    fn generation_execution_profile_rejects_invalid_modality_sets() {
        let (mut catalog, artifact_root) = catalog_with_valid_generation_execution_profile();
        catalog
            .generation_execution_profiles
            .get_mut(&artifact_root)
            .expect("profile")
            .request_modalities = vec![
            Vec::new(),
            vec!["text".to_owned(), "image".to_owned()],
            vec!["image".to_owned(), "text".to_owned()],
            vec!["text".to_owned(), "text".to_owned()],
            vec!["Text".to_owned()],
            vec!["embedding".to_owned()],
        ];

        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("must not be empty")));
        assert!(errors
            .iter()
            .any(|error| error.contains("must be a sorted, unique normalized modality set")));
        assert!(errors
            .iter()
            .any(|error| error.contains("duplicate modality set")));
        assert!(errors
            .iter()
            .any(|error| error.contains("duplicates modality text")));
        assert!(errors
            .iter()
            .any(|error| error.contains("unsupported generation modality \"Text\"")));
        assert!(errors.iter().any(|error| {
            error.contains("modality embedding not served by the bound artifact's model")
        }));

        catalog
            .generation_execution_profiles
            .get_mut(&artifact_root)
            .expect("profile")
            .request_modalities
            .clear();
        errors.clear();
        validate_catalog(&catalog, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("must contain at least one modality set")));
    }

    #[test]
    fn generation_execution_profile_rejects_invalid_or_ambiguous_root_binding() {
        let (mut catalog, artifact_root) = catalog_with_valid_generation_execution_profile();
        let duplicate_model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == artifact_root)
            })
            .expect("bound model")
            .clone();
        catalog.models.push(duplicate_model);

        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert!(errors.iter().any(|error| error
            .contains("must resolve to exactly one primary catalog artifact root, found 2")));

        let profile = catalog
            .generation_execution_profiles
            .remove(&artifact_root)
            .expect("profile");
        let unknown_root = "0".repeat(64);
        assert!(!catalog.models.iter().any(|model| model
            .artifacts
            .values()
            .any(|artifact| artifact.artifact_root == unknown_root)));
        catalog
            .generation_execution_profiles
            .insert(unknown_root, profile.clone());
        errors.clear();
        validate_catalog(&catalog, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("unknown primary catalog artifact root")));

        catalog.generation_execution_profiles.clear();
        catalog
            .generation_execution_profiles
            .insert("A".repeat(64), profile);
        errors.clear();
        validate_catalog(&catalog, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("key must be exact lowercase")));
    }

    #[test]
    fn generation_execution_profile_denies_unknown_value_fields() {
        let error = serde_json::from_value::<CatalogDocument>(serde_json::json!({
            "schema_version": 1,
            "catalog_id": "strict-profile",
            "generated_at": "2026-09-02T00:00:00Z",
            "generation_execution_profiles": {
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa": {
                    "schema_version": 1,
                    "engine": "vllm",
                    "independent_dispatch": true,
                    "request_modalities": [["text"]],
                    "proof_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "unexpected": true
                }
            },
            "models": []
        }))
        .expect_err("profile value must deny unknown fields");

        assert!(error.to_string().contains("unknown field `unexpected`"));
    }

    #[test]
    fn vllm_execution_profile_accepts_strict_bound_policy() {
        let (catalog, artifact_root) = catalog_with_valid_vllm_execution_profile();

        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");
        let profile = catalog
            .vllm_execution_profile(&artifact_root)
            .expect("profile must resolve");
        assert!(!profile.enforce_eager);
        assert_eq!(profile.linear_backend, "auto");
        assert_eq!(profile.moe_backend, "cutlass");
        assert!(profile.speculative_decoding.is_none());
    }

    fn catalog_with_optional_vllm_mode() -> (CatalogDocument, String, String) {
        let mut catalog = repository_catalog();
        let (model, artifact_name, artifact) = catalog
            .models
            .iter()
            .find_map(|model| {
                model
                    .adapter
                    .endpoint_families
                    .iter()
                    .any(|contract| contract.request_attribute_specs.contains_key("min_p"))
                    .then(|| {
                        model
                            .artifacts
                            .iter()
                            .find(|(_, artifact)| artifact.engine == "vllm")
                            .map(|(name, artifact)| (model, name, artifact))
                    })
                    .flatten()
            })
            .expect("catalog includes a vllm artifact with sampling controls");
        let root = artifact.artifact_root.clone();
        let artifact_name = artifact_name.clone();
        let mut canary = model.canary.clone();
        canary.set_id = format!("{}-test-mode", canary.set_id);
        canary.fingerprints.retain(|name, _| name == &artifact_name);
        canary
            .token_prefixes
            .retain(|name, _| name == &artifact_name);
        let endpoint_families = model
            .adapter
            .endpoint_families
            .iter()
            .map(|baseline| {
                let request_attribute_specs = baseline
                    .request_attribute_specs
                    .iter()
                    .filter(|(path, _)| {
                        matches!(path.rsplit('.').next(), Some("min_p" | "logit_bias"))
                    })
                    .map(|(path, spec)| {
                        let mut spec = spec.clone();
                        spec.default = None;
                        if path.ends_with("min_p") {
                            spec.minimum = Some(0.0);
                            spec.maximum = Some(0.0);
                            spec.calibration_values = vec![serde_json::json!(0.0)];
                        } else {
                            spec.enum_values = vec![serde_json::json!({})];
                            spec.calibration_values = spec.enum_values.clone();
                        }
                        (path.clone(), spec)
                    })
                    .collect::<BTreeMap<_, _>>();
                EndpointFamilyContract {
                    family: baseline.family.clone(),
                    request_attributes: request_attribute_specs.keys().cloned().collect(),
                    required_request_attributes: Vec::new(),
                    response_attributes: Vec::new(),
                    required_response_attributes: Vec::new(),
                    request_attribute_specs,
                    response_attribute_specs: BTreeMap::new(),
                    interaction_groups: Vec::new(),
                    speciality_mappings: BTreeMap::new(),
                }
            })
            .collect();
        let mode = CatalogExecutionMode {
            schema_version: 1,
            profile: CatalogExecutionProfile::Vllm(CatalogVllmExecutionProfile {
                schema_version: 1,
                engine: "vllm".to_owned(),
                runtime: None,
                enforce_eager: false,
                compilation_mode: Some(0),
                cudagraph_mode: Some("FULL_DECODE_ONLY".to_owned()),
                linear_backend: "cutlass".to_owned(),
                moe_backend: "cutlass".to_owned(),
                speculative_decoding: Some(CatalogVllmSpeculativeDecodingProfile {
                    method: "mtp".to_owned(),
                    num_speculative_tokens: 3,
                }),
                proof_sha256: "b".repeat(64),
            }),
            generation_execution_profile: Some(CatalogGenerationExecutionProfile {
                schema_version: 1,
                engine: "vllm".to_owned(),
                independent_dispatch: true,
                max_concurrent: None,
                request_modalities: vec![vec!["text".to_owned()]],
                topology: None,
                proof_sha256: "e".repeat(64),
            }),
            requests: mayhem_proto::ExecutionModeRequestPolicy { endpoint_families },
            canary,
            canary_set_sha256: "d".repeat(64),
            modality_fingerprints: model.modality_assessment.calibrated_fingerprints
                [&artifact_name]
                .clone(),
            resource_profiles: model
                .modality_assessment
                .resource_profiles
                .get(&artifact_name)
                .cloned()
                .unwrap_or_default(),
            speciality_calibrations: model
                .speciality_assessment
                .calibrated
                .get(&artifact_name)
                .cloned()
                .unwrap_or_default(),
        };
        catalog.vllm_execution_modes = BTreeMap::from([(
            root.clone(),
            BTreeMap::from([("throughput".to_owned(), mode)]),
        )]);
        (catalog, root, artifact_name)
    }

    fn catalog_with_managed_mode() -> (CatalogDocument, String, String) {
        let (mut catalog, root, name) = catalog_with_optional_vllm_mode();
        let mut mode = catalog
            .vllm_execution_modes
            .remove(&root)
            .unwrap()
            .remove("throughput")
            .unwrap();
        let fixture: CatalogExecutionMode = serde_json::from_str(include_str!(
            "../../mayhem-proto/test-data/managed-execution-mode.json"
        ))
        .unwrap();
        mode.profile = fixture.profile;
        mode.generation_execution_profile = fixture.generation_execution_profile;
        let model = catalog
            .models
            .iter_mut()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap();
        let artifact = model.artifacts.get_mut(&name).unwrap();
        artifact.engine = "openai-compatible".to_owned();
        let mut baseline = mode.profile.managed().unwrap().runtime.clone();
        baseline.runtime_id = "baseline-runtime".to_owned();
        baseline.runtime_recipe_sidecar = "baseline_recipe".to_owned();
        baseline.served_context = 524_288;
        artifact.openai_compatible = Some(baseline);
        catalog
            .managed_execution_modes
            .insert(root.clone(), BTreeMap::from([("arm".to_owned(), mode)]));
        (catalog, root, name)
    }

    #[test]
    fn managed_execution_mode_preserves_canonical_weights_and_baseline_runtime() {
        let (catalog, root, name) = catalog_with_managed_mode();
        let model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap();
        let baseline = serde_json::to_value(&model.artifacts[&name]).unwrap();
        let mode = catalog.execution_mode(&root, "arm").unwrap();
        let mut errors = Vec::new();
        validate_vllm_execution_modes(&catalog, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        let binding = mode.binding(&root, "arm").unwrap();
        assert_eq!(
            binding,
            mayhem_proto::managed_execution_mode_binding(
                &root,
                "arm",
                &serde_json::to_value(mode).unwrap()
            )
            .unwrap()
        );
        let effective = execution_mode_model(model, &name, mode).unwrap();
        let artifact = &effective.artifacts[&name];
        assert_eq!(artifact.artifact_root, root);
        assert_eq!(artifact.source, model.artifacts[&name].source);
        assert_eq!(artifact.weights_bytes, model.artifacts[&name].weights_bytes);
        assert_eq!(
            artifact.tokenizer_sha256,
            model.artifacts[&name].tokenizer_sha256
        );
        assert_eq!(
            artifact.chat_template_sha256,
            model.artifacts[&name].chat_template_sha256
        );
        assert_eq!(
            artifact.openai_compatible.as_ref().unwrap().served_context,
            262_144
        );
        assert!(artifact.sidecars.contains_key("gb10_recipe"));
        assert_eq!(
            serde_json::to_value(&model.artifacts[&name]).unwrap(),
            baseline
        );
        assert_eq!(effective.model_id, model.model_id);
        assert!(catalog_canary_sets(&catalog).contains(&mode.canary.set_id));
    }

    #[test]
    fn managed_execution_mode_cannot_replace_weights_sidecars_or_public_capabilities() {
        let (catalog, root, name) = catalog_with_managed_mode();
        let model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap();
        let mode = catalog.execution_mode(&root, "arm").unwrap();
        for change in 0..6 {
            let mut changed = mode.clone();
            let CatalogExecutionProfile::Managed(profile) = &mut changed.profile else {
                unreachable!()
            };
            match change {
                0 => profile.runtime.served_model = "other/model".to_owned(),
                1 => profile.runtime.snapshot_manifest_sha256 = "11".repeat(32),
                2 => profile.runtime.served_context = 1_048_576,
                3 => {
                    profile.runtime.capabilities.insert("image".to_owned());
                }
                4 => {
                    let (key, sidecar) = model.artifacts[&name].sidecars.iter().next().unwrap();
                    profile.sidecars.insert(key.clone(), sidecar.clone());
                }
                _ => profile.runtime.runtime_recipe_sha256 = "11".repeat(32),
            }
            assert!(
                execution_mode_model(model, &name, &changed).is_err(),
                "change {change}"
            );
        }
        let mut missing_capacity = mode.clone();
        missing_capacity.generation_execution_profile = None;
        assert!(execution_mode_model(model, &name, &missing_capacity).is_err());
        let mut wrong_capacity = mode.clone();
        wrong_capacity
            .generation_execution_profile
            .as_mut()
            .unwrap()
            .max_concurrent = Some(2);
        assert!(execution_mode_model(model, &name, &wrong_capacity).is_err());
    }

    #[test]
    fn vllm_execution_mode_is_optional_and_does_not_narrow_baseline() {
        let (catalog, root, _) = catalog_with_optional_vllm_mode();
        let mut errors = Vec::new();
        validate_vllm_execution_modes(&catalog, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");
        assert!(catalog.execution_mode(&root, "unknown").is_none());
        let mode = catalog.execution_mode(&root, "throughput").unwrap();
        let model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap();
        for baseline in &model.adapter.endpoint_families {
            let Some(spec) = baseline.request_attribute_specs.get("min_p") else {
                continue;
            };
            assert!(mayhem_proto::validate_endpoint_attribute_value(
                spec,
                &serde_json::json!(0.05)
            )
            .is_ok());
            assert!(mode
                .requests
                .validate_request(&baseline.family, &serde_json::json!({"min_p": 0.05}))
                .is_err());
            for value in [serde_json::json!(0), serde_json::json!(0.0)] {
                assert!(mode
                    .requests
                    .validate_request(&baseline.family, &serde_json::json!({"min_p": value}))
                    .is_ok());
            }
        }
        let legacy: CatalogDocument = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "catalog_id": "legacy", "generated_at": "now", "models": [],
        }))
        .unwrap();
        assert!(legacy.vllm_execution_modes.is_empty());
    }

    #[test]
    fn catalog_report_canary_sets_include_execution_modes() {
        let (catalog, root, _) = catalog_with_optional_vllm_mode();
        let mode_canary = catalog
            .execution_mode(&root, "throughput")
            .unwrap()
            .canary
            .set_id
            .clone();

        let canary_sets = catalog_canary_sets(&catalog);

        assert!(canary_sets.contains(&mode_canary));
        for model in &catalog.models {
            assert!(canary_sets.contains(&model.canary.set_id));
        }
    }

    #[test]
    fn execution_mode_model_preserves_identity_defaults_and_baseline() {
        let (catalog, root, artifact_name) = catalog_with_optional_vllm_mode();
        let mode = catalog.execution_mode(&root, "throughput").unwrap();
        let mut model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap()
            .clone();
        let restricted_family = mode
            .requests
            .endpoint_families
            .iter()
            .find(|family| family.request_attribute_specs.contains_key("min_p"))
            .unwrap();
        model
            .adapter
            .endpoint_families
            .iter_mut()
            .find(|family| family.family == restricted_family.family)
            .unwrap()
            .request_attribute_specs
            .get_mut("min_p")
            .unwrap()
            .default = Some(serde_json::json!(0));
        let baseline = format!("{model:#?}");

        let effective = execution_mode_model(&model, &artifact_name, mode).unwrap();

        assert_eq!(format!("{model:#?}"), baseline);
        assert_eq!(effective.model_id, model.model_id);
        assert_eq!(effective.model_class, model.model_class);
        assert_eq!(effective.family, model.family);
        assert_eq!(effective.params_b, model.params_b);
        assert_eq!(effective.tier, model.tier);
        assert_eq!(effective.sampling, model.sampling);
        assert_eq!(effective.artifacts.len(), 1);
        assert!(effective.artifacts.contains_key(&artifact_name));
        let default = effective
            .adapter
            .endpoint_families
            .iter()
            .find(|family| family.family == restricted_family.family)
            .unwrap()
            .request_attribute_specs["min_p"]
            .default
            .as_ref();
        assert_eq!(default, Some(&serde_json::json!(0)));
    }

    #[test]
    fn execution_mode_model_uses_only_mode_evidence() {
        let (catalog, root, artifact_name) = catalog_with_optional_vllm_mode();
        let mode = catalog.execution_mode(&root, "throughput").unwrap();
        let model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap();

        let effective = execution_mode_model(model, &artifact_name, mode).unwrap();

        assert_eq!(
            serde_json::to_value(&effective.canary).unwrap(),
            serde_json::to_value(&mode.canary).unwrap()
        );
        assert_eq!(
            effective.modality_assessment.calibrated_fingerprints,
            BTreeMap::from([(artifact_name.clone(), mode.modality_fingerprints.clone())])
        );
        assert_eq!(
            effective.modality_assessment.resource_profiles,
            BTreeMap::from([(artifact_name.clone(), mode.resource_profiles.clone())])
        );
        assert_eq!(
            effective.speciality_assessment.calibrated,
            BTreeMap::from([(artifact_name, mode.speciality_calibrations.clone())])
        );
    }

    #[test]
    fn execution_mode_model_rejects_invalid_inherited_default() {
        let (catalog, root, artifact_name) = catalog_with_optional_vllm_mode();
        let mode = catalog.execution_mode(&root, "throughput").unwrap();
        let mut model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap()
            .clone();
        let restricted_family = mode
            .requests
            .endpoint_families
            .iter()
            .find(|family| family.request_attribute_specs.contains_key("min_p"))
            .unwrap();
        model
            .adapter
            .endpoint_families
            .iter_mut()
            .find(|family| family.family == restricted_family.family)
            .unwrap()
            .request_attribute_specs
            .get_mut("min_p")
            .unwrap()
            .default = Some(serde_json::json!(0.5));

        let error = execution_mode_model(&model, &artifact_name, mode).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot serve inherited default for min_p"),
            "{error:#}"
        );
    }

    #[test]
    fn execution_mode_model_narrows_endpoint_families() {
        let (catalog, root, artifact_name) = catalog_with_optional_vllm_mode();
        let mut mode = catalog.execution_mode(&root, "throughput").unwrap().clone();
        mode.profile.vllm_mut().unwrap().speculative_decoding = None;
        let selected_family = mode
            .requests
            .endpoint_families
            .iter()
            .find(|family| !family.request_attribute_specs.is_empty())
            .unwrap()
            .clone();
        let expected_family = selected_family.family.clone();
        mode.requests.endpoint_families = vec![selected_family];
        let model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap();

        let effective = execution_mode_model(model, &artifact_name, &mode).unwrap();

        assert_eq!(effective.adapter.endpoint_families.len(), 1);
        assert_eq!(
            effective.adapter.endpoint_families[0].family,
            expected_family
        );
    }

    #[test]
    fn vllm_execution_mode_rejects_widening_defaults_and_incompatible_sampling() {
        let (catalog, root, _) = catalog_with_optional_vllm_mode();
        for mutation in [
            "sampling",
            "default",
            "unknown",
            "family",
            "response",
            "required",
            "inherited",
        ] {
            let mut altered = catalog.clone();
            if mutation == "inherited" {
                let model = altered
                    .models
                    .iter_mut()
                    .find(|model| {
                        model
                            .artifacts
                            .values()
                            .any(|artifact| artifact.artifact_root == root)
                    })
                    .unwrap();
                model.sampling.min_p = Some(0.05);
                for contract in &mut model.adapter.endpoint_families {
                    contract.request_attributes.retain(|path| path != "min_p");
                    contract.request_attribute_specs.remove("min_p");
                }
                let mode = altered
                    .vllm_execution_modes
                    .get_mut(&root)
                    .unwrap()
                    .get_mut("throughput")
                    .unwrap();
                for contract in &mut mode.requests.endpoint_families {
                    contract.request_attributes.retain(|path| path != "min_p");
                    contract.request_attribute_specs.remove("min_p");
                }
                let mut errors = Vec::new();
                validate_vllm_execution_modes(&altered, &mut errors);
                assert!(
                    errors
                        .iter()
                        .any(|error| error.contains("inherit a nonzero min_p")),
                    "{errors:#?}"
                );
                continue;
            }
            let mode = altered
                .vllm_execution_modes
                .get_mut(&root)
                .unwrap()
                .get_mut("throughput")
                .unwrap();
            let contract = mode
                .requests
                .endpoint_families
                .iter_mut()
                .find(|contract| contract.request_attribute_specs.contains_key("min_p"))
                .unwrap();
            match mutation {
                "sampling" => {
                    contract
                        .request_attribute_specs
                        .get_mut("min_p")
                        .unwrap()
                        .maximum = Some(1.0)
                }
                "default" => {
                    contract
                        .request_attribute_specs
                        .get_mut("min_p")
                        .unwrap()
                        .default = Some(serde_json::json!(0.0))
                }
                "unknown" => {
                    contract.request_attribute_specs.insert(
                        "unknown".to_owned(),
                        mayhem_proto::EndpointAttributeSpec::new(EndpointValueType::Number),
                    );
                }
                "family" => contract.family = "unknown".to_owned(),
                "response" => contract.response_attributes.push("choices".to_owned()),
                "required" => contract
                    .required_request_attributes
                    .push("min_p".to_owned()),
                _ => unreachable!(),
            }
            let mut errors = Vec::new();
            validate_vllm_execution_modes(&altered, &mut errors);
            assert!(!errors.is_empty(), "accepted {mutation}");
        }
    }

    #[test]
    fn vllm_execution_mode_never_falls_back_to_baseline_canary_evidence() {
        let (catalog, root, artifact) = catalog_with_optional_vllm_mode();
        for mutation in [
            "canary",
            "prefixes",
            "modality",
            "speciality",
            "tolerance",
            "resources",
        ] {
            let mut altered = catalog.clone();
            let baseline = altered
                .models
                .iter()
                .find(|model| {
                    model
                        .artifacts
                        .values()
                        .any(|artifact| artifact.artifact_root == root)
                })
                .unwrap()
                .canary
                .clone();
            let mode = altered
                .vllm_execution_modes
                .get_mut(&root)
                .unwrap()
                .get_mut("throughput")
                .unwrap();
            match mutation {
                "canary" => mode.canary.set_id = baseline.set_id,
                "prefixes" => {
                    mode.canary.token_prefixes.remove(&artifact);
                }
                "modality" => mode.modality_fingerprints.clear(),
                "resources" => {
                    if mode.resource_profiles.is_empty() {
                        continue;
                    }
                    mode.resource_profiles.clear();
                }
                "speciality" => {
                    if mode.speciality_calibrations.is_empty() {
                        continue;
                    }
                    mode.speciality_calibrations.clear();
                }
                "tolerance" => mode.canary.match_min = 0.5,
                _ => unreachable!(),
            }
            let mut errors = Vec::new();
            validate_vllm_execution_modes(&altered, &mut errors);
            assert!(
                !errors.is_empty(),
                "accepted missing/changed {mutation} evidence"
            );
        }
    }

    #[test]
    fn vllm_execution_mode_parallelism_is_optional_and_requires_own_valid_profile() {
        let (catalog, root, artifact_name) = catalog_with_optional_vllm_mode();
        let baseline_profiles = catalog.generation_execution_profiles.clone();

        let mut missing = catalog.clone();
        missing
            .vllm_execution_modes
            .get_mut(&root)
            .unwrap()
            .get_mut("throughput")
            .unwrap()
            .generation_execution_profile = None;
        let mut errors = Vec::new();
        validate_vllm_execution_modes(&missing, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");
        let mode = missing.execution_mode(&root, "throughput").unwrap();
        assert!(mode
            .profile
            .vllm()
            .is_some_and(|profile| profile.speculative_decoding.is_some()));
        assert!(mode.generation_execution_profile.is_none());
        let model = missing
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap();
        execution_mode_model(model, &artifact_name, mode).unwrap();

        let mut invalid = catalog.clone();
        let invalid_profile = invalid
            .vllm_execution_modes
            .get_mut(&root)
            .unwrap()
            .get_mut("throughput")
            .unwrap()
            .generation_execution_profile
            .as_mut()
            .unwrap();
        invalid_profile.independent_dispatch = false;
        invalid_profile.proof_sha256 = "F".repeat(64);
        invalid_profile.request_modalities = vec![vec!["embedding".to_owned()]];
        errors.clear();
        validate_vllm_execution_modes(&invalid, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("independent_dispatch must be true")));
        assert!(errors
            .iter()
            .any(|error| error.contains("proof_sha256 must be exact lowercase")));
        assert!(errors
            .iter()
            .any(|error| error.contains("unsupported generation modality")));

        let mut non_mtp = missing;
        non_mtp
            .vllm_execution_modes
            .get_mut(&root)
            .unwrap()
            .get_mut("throughput")
            .unwrap()
            .profile
            .vllm_mut()
            .unwrap()
            .speculative_decoding = None;
        errors.clear();
        validate_vllm_execution_modes(&non_mtp, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");
        assert_eq!(catalog.generation_execution_profiles, baseline_profiles);
    }

    #[test]
    fn vllm_execution_mode_isolated_topology_preserves_baseline_and_other_models() {
        let (mut catalog, root, artifact_name) = catalog_with_optional_vllm_mode();
        let baseline = catalog.clone();
        catalog
            .vllm_execution_modes
            .get_mut(&root)
            .unwrap()
            .get_mut("throughput")
            .unwrap()
            .generation_execution_profile
            .as_mut()
            .unwrap()
            .topology = Some(mayhem_proto::GenerationExecutionTopology::IsolatedWorkers);
        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");
        let mode = catalog.execution_mode(&root, "throughput").unwrap();
        let model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap();
        let effective = execution_mode_model(model, &artifact_name, mode).unwrap();
        assert_eq!(effective.sampling, model.sampling);
        assert_eq!(
            serde_json::to_value(&effective.artifacts).unwrap(),
            serde_json::json!({(artifact_name.clone()): model.artifacts[&artifact_name]})
        );
        assert_ne!(
            mode.binding(&root, "throughput").unwrap(),
            baseline
                .execution_mode(&root, "throughput")
                .unwrap()
                .binding(&root, "throughput")
                .unwrap()
        );
        assert_eq!(
            format!("{:?}", catalog.models),
            format!("{:?}", baseline.models)
        );
        assert_eq!(
            catalog.generation_execution_profiles,
            baseline.generation_execution_profiles
        );
        assert_eq!(
            catalog.vllm_execution_profiles,
            baseline.vllm_execution_profiles
        );
        for artifact in catalog
            .models
            .iter()
            .flat_map(|model| model.artifacts.values())
        {
            assert_eq!(
                catalog.generation_execution_profile(&artifact.artifact_root),
                baseline.generation_execution_profile(&artifact.artifact_root)
            );
            if artifact.artifact_root != root {
                assert!(catalog
                    .execution_mode(&artifact.artifact_root, "throughput")
                    .is_none());
            }
        }

        let mut invalid_root = catalog.clone();
        invalid_root
            .generation_execution_profiles
            .insert(root, mode.generation_execution_profile.clone().unwrap());
        validate_catalog(&invalid_root, &mut errors);
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(errors[0].contains("isolated_workers requires an authenticated execution mode"));
    }

    #[test]
    fn vllm_execution_mode_isolated_topology_requires_existing_policy_and_own_proof() {
        let (mut catalog, root, artifact_name) = catalog_with_optional_vllm_mode();
        let root_profile = catalog
            .execution_mode(&root, "throughput")
            .unwrap()
            .generation_execution_profile
            .clone()
            .unwrap();
        // A valid root proof cannot supply a missing or invalid mode-owned proof.
        catalog
            .generation_execution_profiles
            .insert(root.clone(), root_profile);
        catalog
            .vllm_execution_modes
            .get_mut(&root)
            .unwrap()
            .get_mut("throughput")
            .unwrap()
            .generation_execution_profile
            .as_mut()
            .unwrap()
            .topology = Some(mayhem_proto::GenerationExecutionTopology::IsolatedWorkers);
        let mode = catalog.execution_mode(&root, "throughput").unwrap();
        let serialized = serde_json::to_value(mode).unwrap();
        let mut missing_proof = serialized.clone();
        missing_proof["generation_execution_profile"]
            .as_object_mut()
            .unwrap()
            .remove("proof_sha256");
        assert!(serde_json::from_value::<CatalogExecutionMode>(missing_proof).is_err());
        for (pointer, value, expected_error) in [
            (
                "/schema_version",
                serde_json::json!(2),
                "schema_version must be 1",
            ),
            (
                "/profile/engine",
                serde_json::json!("llama.cpp"),
                "engine must be vllm",
            ),
            (
                "/generation_execution_profile/schema_version",
                serde_json::json!(2),
                "schema_version must be 1",
            ),
            (
                "/generation_execution_profile/engine",
                serde_json::json!("llama.cpp"),
                "engine must be vllm",
            ),
            (
                "/generation_execution_profile/independent_dispatch",
                serde_json::json!(false),
                "independent_dispatch must be true",
            ),
            (
                "/generation_execution_profile/proof_sha256",
                serde_json::json!(""),
                "proof_sha256 must be exact lowercase",
            ),
            (
                "/generation_execution_profile/request_modalities",
                serde_json::json!([["embedding"]]),
                "unsupported generation modality",
            ),
            (
                "/requests/endpoint_families",
                serde_json::json!([]),
                "requests must declare an endpoint family",
            ),
            (
                "/canary/set_id",
                serde_json::json!(""),
                "requires its own nonempty canary set",
            ),
            (
                "/canary/token_prefixes",
                serde_json::json!({}),
                "requires its own token prefixes",
            ),
            (
                "/canary_set_sha256",
                serde_json::json!(""),
                "canary_set_sha256 must be exact lowercase",
            ),
        ] {
            let mut invalid = serialized.clone();
            *invalid.pointer_mut(pointer).unwrap() = value;
            let mut altered = catalog.clone();
            altered.vllm_execution_modes.get_mut(&root).unwrap().insert(
                "throughput".to_owned(),
                serde_json::from_value(invalid).unwrap(),
            );
            let mut errors = Vec::new();
            validate_catalog(&altered, &mut errors);
            assert!(
                errors.iter().any(|error| error.contains(expected_error)),
                "{pointer}: {errors:#?}"
            );
            if pointer.starts_with("/generation_execution_profile/") {
                let model = altered
                    .models
                    .iter()
                    .find(|model| {
                        model
                            .artifacts
                            .values()
                            .any(|artifact| artifact.artifact_root == root)
                    })
                    .unwrap();
                assert!(execution_mode_model(
                    model,
                    &artifact_name,
                    altered.execution_mode(&root, "throughput").unwrap(),
                )
                .is_err());
            }
        }
    }

    #[test]
    fn vllm_execution_mode_binding_covers_policy_without_circular_evidence_hash() {
        let (catalog, root, _) = catalog_with_optional_vllm_mode();
        let mode = catalog.execution_mode(&root, "throughput").unwrap();
        let binding = mode.binding(&root, "throughput").unwrap();
        binding.validate().unwrap();
        let mut filled_proof = mode.clone();
        filled_proof.profile.vllm_mut().unwrap().proof_sha256 = "c".repeat(64);
        assert_eq!(filled_proof.binding(&root, "throughput").unwrap(), binding);
        let mut filled_generation_proof = mode.clone();
        filled_generation_proof
            .generation_execution_profile
            .as_mut()
            .unwrap()
            .proof_sha256 = "f".repeat(64);
        assert_eq!(
            filled_generation_proof
                .binding(&root, "throughput")
                .unwrap(),
            binding
        );
        let mut changed_generation_policy = mode.clone();
        changed_generation_policy
            .generation_execution_profile
            .as_mut()
            .unwrap()
            .request_modalities
            .push(vec!["audio".to_owned(), "text".to_owned()]);
        assert_ne!(
            changed_generation_policy
                .binding(&root, "throughput")
                .unwrap(),
            binding
        );
        assert_ne!(
            mode.binding(&"a".repeat(64), "throughput").unwrap(),
            binding
        );
        assert_ne!(mode.binding(&root, "different").unwrap(), binding);
        let mut changed_runtime = mode.clone();
        changed_runtime.profile.vllm_mut().unwrap().runtime =
            Some(crate::python_runtime::VllmRuntime::FlashinferSpeculativeMetadataV1);
        assert_ne!(
            changed_runtime.binding(&root, "throughput").unwrap(),
            binding
        );
        let mut changed = mode.clone();
        changed
            .profile
            .vllm_mut()
            .unwrap()
            .speculative_decoding
            .as_mut()
            .unwrap()
            .num_speculative_tokens = 2;
        assert_ne!(changed.binding(&root, "throughput").unwrap(), binding);
        let mut changed = mode.clone();
        changed.canary.set_id.push_str("-different");
        assert_ne!(changed.binding(&root, "throughput").unwrap(), binding);
        let mut changed = mode.clone();
        changed.canary_set_sha256 = "e".repeat(64);
        assert_ne!(changed.binding(&root, "throughput").unwrap(), binding);
        let mut changed = mode.clone();
        changed.requests.endpoint_families.clear();
        assert_ne!(changed.binding(&root, "throughput").unwrap(), binding);
        assert!(mode.binding(&root.to_uppercase(), "throughput").is_err());
        assert!(mode.binding(&root, "baseline").is_err());
        let mut invalid = serde_json::to_value(mode).unwrap();
        invalid["unexpected"] = serde_json::json!(true);
        assert!(serde_json::from_value::<CatalogExecutionMode>(invalid).is_err());
    }

    #[test]
    fn vllm_execution_mode_rejects_unowned_ambiguous_and_non_vllm_artifacts() {
        let (catalog, root, _) = catalog_with_optional_vllm_mode();
        for mutation in ["unknown", "ambiguous", "engine"] {
            let mut altered = catalog.clone();
            match mutation {
                "unknown" => {
                    let modes = altered.vllm_execution_modes.remove(&root).unwrap();
                    altered.vllm_execution_modes.insert("a".repeat(64), modes);
                }
                "ambiguous" => {
                    let owner = altered
                        .models
                        .iter()
                        .find(|model| {
                            model
                                .artifacts
                                .values()
                                .any(|artifact| artifact.artifact_root == root)
                        })
                        .unwrap()
                        .clone();
                    altered.models.push(owner);
                }
                "engine" => {
                    for artifact in altered
                        .models
                        .iter_mut()
                        .flat_map(|model| model.artifacts.values_mut())
                    {
                        if artifact.artifact_root == root {
                            artifact.engine = "llama.cpp".to_owned();
                        }
                    }
                }
                _ => unreachable!(),
            }
            let mut errors = Vec::new();
            validate_vllm_execution_modes(&altered, &mut errors);
            assert!(!errors.is_empty(), "accepted {mutation}");
        }
    }

    #[test]
    fn vllm_execution_mode_canary_file_verification_binds_exact_input_bytes() {
        let (mut catalog, root, _) = catalog_with_optional_vllm_mode();
        let model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../catalog/canaries")
            .join(format!("{}.json", model.canary.set_id));
        let mut canary: Value = serde_json::from_slice(&fs::read(source).unwrap()).unwrap();
        let mode = catalog
            .vllm_execution_modes
            .get_mut(&root)
            .unwrap()
            .get_mut("throughput")
            .unwrap();
        canary["set_id"] = Value::String(mode.canary.set_id.clone());
        let bytes = serde_json::to_vec(&canary).unwrap();
        mode.canary_set_sha256 = format!("{:x}", Sha256::digest(&bytes));
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mayhem-mode-canary-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.join(format!("{}.json", mode.canary.set_id));
        fs::write(&path, &bytes).unwrap();
        let mut errors = Vec::new();
        validate_execution_mode_canary_files(&catalog, &dir, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        fs::write(&path, serde_json::to_vec_pretty(&canary).unwrap()).unwrap();
        validate_execution_mode_canary_files(&catalog, &dir, &mut errors);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("input bytes do not match")),
            "{errors:#?}"
        );
        fs::remove_file(&path).unwrap();
        errors.clear();
        validate_execution_mode_canary_files(&catalog, &dir, &mut errors);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("cannot read mode canary")),
            "{errors:#?}"
        );
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn vllm_execution_profile_compilation_controls_are_optional_and_roundtrip() {
        let (mut catalog, root) = catalog_with_valid_vllm_execution_profile();
        let profile = catalog.vllm_execution_profiles.get_mut(&root).unwrap();
        let legacy = serde_json::to_value(&*profile).unwrap();
        assert!(legacy.get("compilation_mode").is_none());
        assert!(legacy.get("cudagraph_mode").is_none());
        let restored: CatalogVllmExecutionProfile = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), legacy);

        for mode in 0..=3 {
            for graph in [
                "NONE",
                "FULL_DECODE_ONLY",
                "FULL",
                "PIECEWISE",
                "FULL_AND_PIECEWISE",
            ] {
                let profile = catalog.vllm_execution_profiles.get_mut(&root).unwrap();
                profile.compilation_mode = Some(mode);
                profile.cudagraph_mode = Some(graph.to_owned());
                let encoded = serde_json::to_value(&*profile).unwrap();
                assert_eq!(encoded["compilation_mode"], serde_json::json!(mode));
                assert_eq!(encoded["cudagraph_mode"], serde_json::json!(graph));
                let restored: CatalogVllmExecutionProfile =
                    serde_json::from_value(encoded).unwrap();
                assert_eq!(*profile, restored);
                let mut errors = Vec::new();
                validate_vllm_execution_profiles(&catalog, &mut errors);
                assert!(errors.is_empty(), "{errors:?}");
            }
        }
    }

    #[test]
    fn vllm_execution_profile_rejects_invalid_or_eager_compilation_controls() {
        let (mut catalog, root) = catalog_with_valid_vllm_execution_profile();
        for (eager, mode, graph) in [
            (false, Some(4), None),
            (false, None, Some("full")),
            (false, None, Some("UNKNOWN")),
            (true, Some(1), None),
            (true, None, Some("FULL_DECODE_ONLY")),
        ] {
            let profile = catalog.vllm_execution_profiles.get_mut(&root).unwrap();
            profile.enforce_eager = eager;
            profile.compilation_mode = mode;
            profile.cudagraph_mode = graph.map(str::to_owned);
            let mut errors = Vec::new();
            validate_vllm_execution_profiles(&catalog, &mut errors);
            assert!(!errors.is_empty(), "{eager:?} {mode:?} {graph:?}");
        }
        let profile = catalog.vllm_execution_profiles.get_mut(&root).unwrap();
        profile.compilation_mode = Some(0);
        profile.cudagraph_mode = Some("NONE".to_owned());
        let encoded = serde_json::to_value(&*profile).unwrap();
        let mut errors = Vec::new();
        validate_vllm_execution_profiles(&catalog, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        for (field, value) in [
            ("compilation_mode", serde_json::json!(-1)),
            ("compilation_mode", serde_json::json!(true)),
            ("compilation_mode", serde_json::json!(0.0)),
            ("compilation_mode", serde_json::json!("0")),
            ("cudagraph_mode", serde_json::json!(0)),
        ] {
            let mut invalid = encoded.clone();
            invalid[field] = value;
            assert!(serde_json::from_value::<CatalogVllmExecutionProfile>(invalid).is_err());
        }
    }

    #[test]
    fn vllm_mtp_profile_rejects_models_exposing_incompatible_sampling_attributes() {
        let (mut catalog, artifact_root) = catalog_with_valid_vllm_execution_profile();
        let owning_model = catalog
            .models
            .iter_mut()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == artifact_root)
            })
            .expect("owning model");
        for contract in &mut owning_model.adapter.endpoint_families {
            contract.request_attributes.retain(|attribute| {
                !matches!(attribute.rsplit('.').next(), Some("min_p" | "logit_bias"))
            });
        }
        catalog
            .vllm_execution_profiles
            .get_mut(&artifact_root)
            .expect("profile")
            .speculative_decoding = Some(CatalogVllmSpeculativeDecodingProfile {
            method: "mtp".to_owned(),
            num_speculative_tokens: 2,
        });

        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let owning_model = catalog
            .models
            .iter_mut()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == artifact_root)
            })
            .expect("owning model");
        owning_model.adapter.endpoint_families[0]
            .request_attributes
            .push("min_p".to_owned());
        errors.clear();
        validate_catalog(&catalog, &mut errors);
        assert!(errors.iter().any(|error| {
            error.contains("cannot be enabled")
                && error.contains("incompatible request attribute(s): min_p")
        }));

        let attributes = &mut catalog
            .models
            .iter_mut()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == artifact_root)
            })
            .expect("owning model")
            .adapter
            .endpoint_families[0]
            .request_attributes;
        attributes.retain(|attribute| attribute != "min_p");
        attributes.push("parameters.logit_bias".to_owned());
        errors.clear();
        validate_catalog(&catalog, &mut errors);
        assert!(errors.iter().any(|error| {
            error.contains("cannot be enabled")
                && error.contains("incompatible request attribute(s): logit_bias")
        }));
    }

    #[test]
    fn vllm_mtp_profile_rejects_incompatible_sampling_defaults() {
        let (mut catalog, root) = catalog_with_valid_vllm_execution_profile();
        let model = catalog
            .models
            .iter_mut()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == root)
            })
            .unwrap();
        for contract in &mut model.adapter.endpoint_families {
            contract.request_attributes.retain(|attribute| {
                !matches!(attribute.rsplit('.').next(), Some("min_p" | "logit_bias"))
            });
        }
        model.sampling.min_p = Some(0.1);
        catalog
            .vllm_execution_profiles
            .get_mut(&root)
            .unwrap()
            .speculative_decoding = Some(CatalogVllmSpeculativeDecodingProfile {
            method: "mtp".to_owned(),
            num_speculative_tokens: 2,
        });
        let mut errors = Vec::new();
        validate_vllm_execution_profiles(&catalog, &mut errors);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("nonzero min_p sampling default")),
            "{errors:?}"
        );
    }

    #[test]
    fn vllm_execution_profile_rejects_invalid_policy_values() {
        let (mut catalog, artifact_root) = catalog_with_valid_vllm_execution_profile();
        let profile = catalog
            .vllm_execution_profiles
            .get_mut(&artifact_root)
            .expect("profile");
        profile.schema_version = 2;
        profile.engine = "llama.cpp".to_owned();
        profile.linear_backend = "unsafe-linear".to_owned();
        profile.moe_backend = "unsafe-moe".to_owned();
        profile.proof_sha256 = "B".repeat(64);
        profile.speculative_decoding = Some(CatalogVllmSpeculativeDecodingProfile {
            method: "draft_model".to_owned(),
            num_speculative_tokens: 0,
        });

        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        for expected in [
            "schema_version must be 1",
            "engine must be vllm",
            "does not match bound artifact engine",
            "linear_backend must be one of auto, cutlass",
            "moe_backend must be one of auto, cutlass",
            "proof_sha256 must be exact lowercase",
            "speculative_decoding.method must be mtp",
            "num_speculative_tokens must be between 1 and 32",
        ] {
            assert!(
                errors.iter().any(|error| error.contains(expected)),
                "missing {expected:?} in {errors:#?}"
            );
        }

        let profile = catalog
            .vllm_execution_profiles
            .get_mut(&artifact_root)
            .expect("profile");
        profile.schema_version = 1;
        profile.engine = "vllm".to_owned();
        profile.linear_backend = "auto".to_owned();
        profile.moe_backend = "auto".to_owned();
        profile.proof_sha256 = "b".repeat(64);
        profile.speculative_decoding = Some(CatalogVllmSpeculativeDecodingProfile {
            method: "mtp".to_owned(),
            num_speculative_tokens: MAX_VLLM_SPECULATIVE_TOKENS + 1,
        });
        errors.clear();
        validate_catalog(&catalog, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("num_speculative_tokens must be between 1 and 32")));
    }

    #[test]
    fn vllm_execution_profile_rejects_unknown_ambiguous_and_non_vllm_roots() {
        let (mut catalog, artifact_root) = catalog_with_valid_vllm_execution_profile();
        let profile = catalog
            .vllm_execution_profiles
            .remove(&artifact_root)
            .expect("profile");

        catalog
            .vllm_execution_profiles
            .insert("0".repeat(64), profile.clone());
        let mut errors = Vec::new();
        validate_catalog(&catalog, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("unknown primary catalog artifact root")));

        catalog.vllm_execution_profiles.clear();
        catalog
            .vllm_execution_profiles
            .insert("A".repeat(64), profile.clone());
        errors.clear();
        validate_catalog(&catalog, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("key must be exact lowercase")));

        catalog.vllm_execution_profiles.clear();
        catalog
            .vllm_execution_profiles
            .insert(artifact_root.clone(), profile.clone());
        let duplicate_model = catalog
            .models
            .iter()
            .find(|model| {
                model
                    .artifacts
                    .values()
                    .any(|artifact| artifact.artifact_root == artifact_root)
            })
            .expect("bound model")
            .clone();
        catalog.models.push(duplicate_model);
        errors.clear();
        validate_catalog(&catalog, &mut errors);
        assert!(errors.iter().any(|error| error
            .contains("must resolve to exactly one primary catalog artifact root, found 2")));

        catalog.models.pop();
        let mut root_counts = BTreeMap::<String, usize>::new();
        for artifact in catalog
            .models
            .iter()
            .flat_map(|model| model.artifacts.values())
        {
            *root_counts
                .entry(artifact.artifact_root.clone())
                .or_default() += 1;
        }
        let non_vllm_root = catalog
            .models
            .iter()
            .flat_map(|model| model.artifacts.values())
            .find(|artifact| {
                artifact.engine != "vllm"
                    && root_counts.get(&artifact.artifact_root).copied() == Some(1)
            })
            .expect("repository catalog must contain a uniquely rooted non-vLLM artifact")
            .artifact_root
            .clone();
        catalog.vllm_execution_profiles.clear();
        catalog
            .vllm_execution_profiles
            .insert(non_vllm_root, profile);
        errors.clear();
        validate_catalog(&catalog, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("must bind a vllm artifact")));
    }

    #[test]
    fn vllm_execution_profile_runtime_source_roundtrip_and_legacy_default() {
        let source = serde_json::json!({
            "schema_version": 1,
            "engine": "vllm",
            "enforce_eager": false,
            "linear_backend": "auto",
            "moe_backend": "cutlass",
            "proof_sha256": "b".repeat(64),
        });
        let legacy: CatalogVllmExecutionProfile = serde_json::from_value(source.clone()).unwrap();
        assert_eq!(legacy.runtime, None);
        assert_eq!(serde_json::to_value(&legacy).unwrap(), source);

        let mut explicit_default = source.clone();
        explicit_default["runtime"] = serde_json::Value::Null;
        let default: CatalogVllmExecutionProfile =
            serde_json::from_value(explicit_default).unwrap();
        assert_eq!(default, legacy);
        assert_eq!(serde_json::to_value(default).unwrap(), source);

        let mut selected_source = source;
        selected_source["runtime"] = serde_json::json!("flashinfer_speculative_metadata_v1");
        let selected: CatalogVllmExecutionProfile =
            serde_json::from_value(selected_source.clone()).unwrap();
        assert_eq!(
            selected.runtime,
            Some(crate::python_runtime::VllmRuntime::FlashinferSpeculativeMetadataV1)
        );
        assert_eq!(serde_json::to_value(selected).unwrap(), selected_source);

        selected_source["runtime"] = serde_json::json!("unknown_runtime");
        let error =
            serde_json::from_value::<CatalogVllmExecutionProfile>(selected_source).unwrap_err();
        assert!(error.to_string().contains("unknown variant"), "{error}");
    }

    #[test]
    fn vllm_execution_profile_denies_unknown_fields() {
        let profile_error = serde_json::from_value::<CatalogDocument>(serde_json::json!({
            "schema_version": 1,
            "catalog_id": "strict-vllm-profile",
            "generated_at": "2026-09-04T00:00:00Z",
            "vllm_execution_profiles": {
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa": {
                    "schema_version": 1,
                    "engine": "vllm",
                    "enforce_eager": false,
                    "linear_backend": "auto",
                    "moe_backend": "cutlass",
                    "proof_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    "unexpected": true
                }
            },
            "models": []
        }))
        .expect_err("vLLM profile value must deny unknown fields");
        assert!(profile_error
            .to_string()
            .contains("unknown field `unexpected`"));

        let speculative_error = serde_json::from_value::<CatalogDocument>(serde_json::json!({
            "schema_version": 1,
            "catalog_id": "strict-vllm-speculative-profile",
            "generated_at": "2026-09-04T00:00:00Z",
            "vllm_execution_profiles": {
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa": {
                    "schema_version": 1,
                    "engine": "vllm",
                    "enforce_eager": false,
                    "linear_backend": "auto",
                    "moe_backend": "cutlass",
                    "speculative_decoding": {
                        "method": "mtp",
                        "num_speculative_tokens": 2,
                        "unexpected": true
                    },
                    "proof_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }
            },
            "models": []
        }))
        .expect_err("speculative profile value must deny unknown fields");
        assert!(speculative_error
            .to_string()
            .contains("unknown field `unexpected`"));
    }

    #[test]
    fn scalar_enum_can_narrow_task_standard_string_bounds() {
        let contract =
            endpoint_contract_template(mayhem_proto::ENDPOINT_HF_TEXT_TO_SPEECH).unwrap();
        let standard = &contract.request_attribute_specs["parameters.voice"];
        let mut spec = standard.clone();
        spec.min_length = None;
        spec.max_length = None;
        spec.enum_values = vec![serde_json::json!("default")];
        spec.default = Some(serde_json::json!("default"));
        spec.calibration_values = vec![serde_json::json!("default")];

        let mut errors = Vec::new();
        validate_endpoint_attribute_spec(
            "admin/tts",
            &contract.family,
            "request",
            "parameters.voice",
            &spec,
            standard,
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:#?}");

        spec.enum_values = vec![serde_json::json!("")];
        spec.default = Some(serde_json::json!(""));
        spec.calibration_values = vec![serde_json::json!("")];
        validate_endpoint_attribute_spec(
            "admin/tts",
            &contract.family,
            "request",
            "parameters.voice",
            &spec,
            standard,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| error.contains("omits the task-standard minimum length")));
    }

    #[test]
    fn chatterbox_endpoint_surface_is_exact_and_source_bound() {
        let mut model = verification_test_model(
            "ResembleAI/chatterbox",
            MODEL_CLASS_TTS,
            "chatterbox",
            CanaryRef {
                set_id: "canary-tts-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_AUDIO_FINGERPRINT.to_owned(),
                verification_tolerance_bps: Some(1_000),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );

        for contract in &mut model.adapter.endpoint_families {
            let (request_attributes, required_request_attributes, controls) =
                match contract.family.as_str() {
                    mayhem_proto::ENDPOINT_OPENAI_AUDIO_SPEECH => (
                        CHATTERBOX_OPENAI_REQUEST_ATTRIBUTES,
                        CHATTERBOX_OPENAI_REQUIRED_REQUEST_ATTRIBUTES,
                        CHATTERBOX_OPENAI_CONTROL_SPECS,
                    ),
                    mayhem_proto::ENDPOINT_HF_TEXT_TO_SPEECH => (
                        CHATTERBOX_HF_REQUEST_ATTRIBUTES,
                        CHATTERBOX_HF_REQUIRED_REQUEST_ATTRIBUTES,
                        CHATTERBOX_HF_CONTROL_SPECS,
                    ),
                    family => panic!("unexpected TTS family {family}"),
                };
            contract.request_attributes = request_attributes
                .iter()
                .map(|attribute| (*attribute).to_owned())
                .collect();
            contract.required_request_attributes = required_request_attributes
                .iter()
                .map(|attribute| (*attribute).to_owned())
                .collect();
            contract.response_attributes = CHATTERBOX_RESPONSE_ATTRIBUTES
                .iter()
                .map(|attribute| (*attribute).to_owned())
                .collect();
            contract.required_response_attributes = contract.response_attributes.clone();
            contract
                .request_attribute_specs
                .retain(|path, _| request_attributes.contains(&path.as_str()));
            contract
                .response_attribute_specs
                .retain(|path, _| CHATTERBOX_RESPONSE_ATTRIBUTES.contains(&path.as_str()));

            for (path, value_type, default, minimum, maximum) in controls {
                let spec = contract.request_attribute_specs.get_mut(*path).unwrap();
                spec.value_types = vec![*value_type];
                spec.default = Some(serde_json::json!(default));
                spec.enum_values.clear();
                spec.minimum = Some(*minimum);
                spec.maximum = Some(*maximum);
                spec.calibration_values = vec![serde_json::json!(default)];
            }
            let voice_path = if contract.family == mayhem_proto::ENDPOINT_OPENAI_AUDIO_SPEECH {
                let model_spec = contract.request_attribute_specs.get_mut("model").unwrap();
                model_spec.default = None;
                model_spec.enum_values = vec![serde_json::json!(model.model_id)];
                model_spec.calibration_values = vec![serde_json::json!(model.model_id)];
                let format_spec = contract
                    .request_attribute_specs
                    .get_mut("response_format")
                    .unwrap();
                format_spec.default = Some(serde_json::json!("wav"));
                format_spec.enum_values = vec![serde_json::json!("wav")];
                format_spec.calibration_values = vec![serde_json::json!("wav")];
                "voice"
            } else {
                "parameters.voice"
            };
            let voice_spec = contract
                .request_attribute_specs
                .get_mut(voice_path)
                .unwrap();
            voice_spec.value_types = vec![EndpointValueType::String];
            voice_spec.default = Some(serde_json::json!("default"));
            voice_spec.enum_values = vec![serde_json::json!("default")];
            voice_spec.min_length = None;
            voice_spec.max_length = None;
            voice_spec.calibration_values = vec![serde_json::json!("default")];
        }

        let mut errors = Vec::new();
        validate_chatterbox_endpoint_surface(&model, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        model
            .adapter
            .endpoint_families
            .iter_mut()
            .find(|contract| contract.family == mayhem_proto::ENDPOINT_OPENAI_AUDIO_SPEECH)
            .unwrap()
            .request_attributes
            .push("speed".to_owned());
        validate_chatterbox_endpoint_surface(&model, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("request_attributes must match")));
    }

    #[test]
    fn absent_catalog_attestation_authority_is_tier1_only() {
        let authority: CatalogAttestationAuthority =
            serde_json::from_value(serde_json::json!({ "models": [] })).unwrap();
        let mut errors = Vec::new();
        validate_catalog_attestation_authority(&authority, &mut errors);

        assert!(authority.is_tier1_only());
        assert!(errors.is_empty());
    }

    #[test]
    fn invalid_catalog_attestation_authority_degrades_to_tier1_only() {
        let bytes = serde_json::to_vec(&serde_json::json!({
            "attestation_policy_chain": [],
            "enclave_attestation_bindings": []
        }))
        .unwrap();
        let (authority, errors) = validated_catalog_attestation_authority(&bytes);

        assert!(authority.is_tier1_only());
        assert!(errors
            .iter()
            .any(|error| error.contains("must not be present but empty")));
    }

    #[test]
    fn catalog_attestation_authority_uses_canonical_chain_validator() {
        let binding = AdminEnclaveAttestationBinding {
            enclave_id: "11".repeat(32),
            kind: mayhem_proto::HardwareQuoteKind::Tpm2QuoteEk,
            platform: Some("windows-tpm2".to_owned()),
            measurement_trust_data: BTreeMap::new(),
        };
        let mut errors = Vec::new();
        validate_catalog_attestation_authority(
            &CatalogAttestationAuthority {
                attestation_policy_chain: None,
                enclave_attestation_bindings: vec![binding],
            },
            &mut errors,
        );

        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("require an attestation policy chain"));
    }

    #[test]
    fn huggingface_resolve_url_requires_safe_pinned_catalog_reference() {
        let source = SourceRef {
            kind: "huggingface".to_owned(),
            repo: "admin-approved/model-4bit".to_owned(),
            revision: "1".repeat(40),
            publisher_key: None,
        };

        assert_eq!(
            huggingface_resolve_url(&source, "snapshots/model.safetensors").unwrap(),
            format!(
                "https://huggingface.co/admin-approved/model-4bit/resolve/{}/snapshots/model.safetensors",
                "1".repeat(40)
            )
        );

        let mut branch = source.clone();
        branch.revision = "main".to_owned();
        assert!(huggingface_resolve_url(&branch, "model.safetensors").is_err());

        let mut unsafe_repo = source.clone();
        unsafe_repo.repo = "admin/model/extra".to_owned();
        assert!(huggingface_resolve_url(&unsafe_repo, "model.safetensors").is_err());

        assert!(huggingface_resolve_url(&source, "../model.safetensors").is_err());
        assert!(huggingface_resolve_url(&source, "/model.safetensors").is_err());
        assert!(huggingface_resolve_url(&source, "model.safetensors?download=1").is_err());
    }

    #[test]
    fn source_status_ok_accepts_success_and_redirect_only() {
        assert!(source_status_ok(200));
        assert!(source_status_ok(302));
        assert!(!source_status_ok(401));
        assert!(!source_status_ok(404));
        assert!(!source_status_ok(500));
    }

    #[test]
    fn ace_step_artifact_requires_the_exact_signed_component_inventory() {
        let mut model = verification_test_model(
            "admin/ace-step@sft",
            MODEL_CLASS_MUSIC_GENERATION,
            "ace-step",
            CanaryRef {
                set_id: "canary-music-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_AUDIO_FINGERPRINT.to_owned(),
                verification_tolerance_bps: Some(1_000),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([(
                        "music".to_owned(),
                        format!("audiospec-v1:1000:{}", "01".repeat(256)),
                    )]),
                )]),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let artifact = model.artifacts.get_mut("fixture").unwrap();
        artifact.sidecars = ACE_STEP_REQUIRED_SIDECARS
            .iter()
            .enumerate()
            .map(|(index, (name, path))| {
                (
                    (*name).to_owned(),
                    CatalogArtifactSidecar {
                        source: artifact.source.clone(),
                        upstream_source: None,
                        path: (*path).to_owned(),
                        artifact_root: format!("{index:064x}"),
                        artifact_root_kind: "blake3_merkle_v1".to_owned(),
                        weights_bytes: 1,
                        source_sha256: format!("{:064x}", index + 1),
                    },
                )
            })
            .collect();

        let mut errors = Vec::new();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            model.artifacts.get("fixture").unwrap(),
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:#?}");

        let mut missing = model.artifacts["fixture"].clone();
        missing.sidecars.remove("ace_vae_model");
        let mut errors = Vec::new();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &missing,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| error.contains("needs sidecar ace_vae_model")));

        let mut extra = model.artifacts["fixture"].clone();
        extra.sidecars.insert(
            "provider_code".to_owned(),
            CatalogArtifactSidecar {
                source: extra.source.clone(),
                upstream_source: None,
                path: "provider.py".to_owned(),
                artifact_root: "b".repeat(64),
                artifact_root_kind: "blake3_merkle_v1".to_owned(),
                weights_bytes: 1,
                source_sha256: "c".repeat(64),
            },
        );
        let mut errors = Vec::new();
        validate_artifact(&model.model_id, &model.tier, "fixture", &extra, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("unapproved sidecar provider_code")));
    }

    #[test]
    fn chatterbox_artifact_requires_the_exact_pinned_model_inventory() {
        let mut model = verification_test_model(
            "resembleai/chatterbox@pytorch",
            MODEL_CLASS_TTS,
            "chatterbox",
            CanaryRef {
                set_id: "canary-tts-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_AUDIO_FINGERPRINT.to_owned(),
                verification_tolerance_bps: Some(1_000),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        {
            let artifact = model.artifacts.get_mut("fixture").unwrap();
            artifact.engine = "chatterbox".to_owned();
            artifact.source.kind = "huggingface".to_owned();
            artifact.source.repo = CHATTERBOX_MODEL_REPO.to_owned();
            artifact.source.revision = mayhem_engine::CHATTERBOX_MODEL_REVISION.to_owned();
            artifact.path = CHATTERBOX_PRIMARY_PATH.to_owned();
            artifact.sidecars = CHATTERBOX_REQUIRED_SIDECARS
                .iter()
                .enumerate()
                .map(|(index, (name, path))| {
                    (
                        (*name).to_owned(),
                        CatalogArtifactSidecar {
                            source: artifact.source.clone(),
                            upstream_source: None,
                            path: (*path).to_owned(),
                            artifact_root: format!("{index:064x}"),
                            artifact_root_kind: "blake3_merkle_v1".to_owned(),
                            weights_bytes: 1,
                            source_sha256: format!("{:064x}", index + 1),
                        },
                    )
                })
                .collect();
        }
        let artifact = model.artifacts["fixture"].clone();

        let mut errors = Vec::new();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &artifact,
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:#?}");

        let mut mirrored = artifact.clone();
        let canonical_upstream = mirrored.source.clone();
        mirrored.upstream_source = Some(canonical_upstream.clone());
        mirrored.source.repo = "admin/chatterbox-release".to_owned();
        mirrored.source.revision = "a".repeat(40);
        for sidecar in mirrored.sidecars.values_mut() {
            sidecar.upstream_source = Some(canonical_upstream.clone());
            sidecar.source = mirrored.source.clone();
        }
        errors.clear();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &mirrored,
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:#?}");

        let mut missing = artifact.clone();
        missing.sidecars.remove("chatterbox_s3gen");
        errors.clear();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &missing,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| error.contains("needs sidecar chatterbox_s3gen")));

        let mut mutable_revision = artifact.clone();
        mutable_revision.source.revision = "f".repeat(40);
        errors.clear();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &mutable_revision,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| error.contains("chatterbox upstream source must be huggingface")));

        let mut split_release = mirrored;
        split_release
            .sidecars
            .get_mut("chatterbox_s3gen")
            .unwrap()
            .source
            .revision = "b".repeat(40);
        errors.clear();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &split_release,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| error.contains("must share the primary release source")));

        let mut extra = artifact.clone();
        extra.sidecars.insert(
            "provider_local_voice".to_owned(),
            CatalogArtifactSidecar {
                source: artifact.source.clone(),
                upstream_source: None,
                path: "provider-local.pt".to_owned(),
                artifact_root: "a".repeat(64),
                artifact_root_kind: "blake3_merkle_v1".to_owned(),
                weights_bytes: 1,
                source_sha256: "b".repeat(64),
            },
        );
        errors.clear();
        validate_artifact(&model.model_id, &model.tier, "fixture", &extra, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("unapproved sidecar provider_local_voice")));
    }

    fn needle_artifact_fixture(engine: &str) -> (CatalogModel, CatalogArtifact) {
        let mut model = verification_test_model(
            "Cactus-Compute/needle@transformers",
            DEFAULT_MODEL_CLASS,
            engine,
            CanaryRef {
                set_id: "canary-tools-v1".to_owned(),
                match_min: 1.0,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let artifact = {
            let artifact = model.artifacts.get_mut("fixture").unwrap();
            artifact.source = SourceRef {
                kind: "huggingface".to_owned(),
                repo: NEEDLE_MODEL_REPO.to_owned(),
                revision: NEEDLE_MODEL_REVISION.to_owned(),
                publisher_key: None,
            };
            artifact.path = NEEDLE_PRIMARY_PATH.to_owned();
            artifact.sidecars = NEEDLE_REQUIRED_SIDECARS
                .iter()
                .enumerate()
                .map(|(index, (sidecar_name, path, repo, revision))| {
                    (
                        (*sidecar_name).to_owned(),
                        CatalogArtifactSidecar {
                            source: SourceRef {
                                kind: "huggingface".to_owned(),
                                repo: (*repo).to_owned(),
                                revision: (*revision).to_owned(),
                                publisher_key: None,
                            },
                            upstream_source: None,
                            path: (*path).to_owned(),
                            artifact_root: format!("{:064x}", index + 1),
                            artifact_root_kind: "blake3_merkle_v1".to_owned(),
                            weights_bytes: 1,
                            source_sha256: format!("{:064x}", index + 2),
                        },
                    )
                })
                .collect();
            artifact.clone()
        };
        (model, artifact)
    }

    #[test]
    fn needle_catalog_validation_accepts_direct_pinned_inventory_for_both_engines() {
        for engine in ["needle-cpu", "needle-gpu"] {
            let (model, artifact) = needle_artifact_fixture(engine);
            let mut errors = Vec::new();
            validate_artifact(
                &model.model_id,
                &model.tier,
                "fixture",
                &artifact,
                &mut errors,
            );
            assert!(errors.is_empty(), "{engine}: {errors:#?}");
        }
    }

    #[test]
    fn needle_catalog_validation_accepts_one_canonical_mirrored_release() {
        let (model, mut artifact) = needle_artifact_fixture("needle-gpu");
        let mirror = SourceRef {
            kind: "huggingface".to_owned(),
            repo: "TracNetwork/needle-release".to_owned(),
            revision: "a".repeat(40),
            publisher_key: None,
        };
        artifact.upstream_source = Some(artifact.source.clone());
        artifact.source = mirror.clone();
        for (sidecar_name, _, repo, revision) in NEEDLE_REQUIRED_SIDECARS {
            let sidecar = artifact.sidecars.get_mut(*sidecar_name).unwrap();
            sidecar.upstream_source = Some(SourceRef {
                kind: "huggingface".to_owned(),
                repo: (*repo).to_owned(),
                revision: (*revision).to_owned(),
                publisher_key: None,
            });
            sidecar.source = mirror.clone();
        }

        let mut errors = Vec::new();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &artifact,
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:#?}");
    }

    #[test]
    fn needle_catalog_validation_rejects_wrong_or_split_sources() {
        let (model, mut direct) = needle_artifact_fixture("needle-cpu");
        direct.source.revision = "b".repeat(40);
        let mut errors = Vec::new();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &direct,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| error.contains("direct Needle primary artifact must use")));

        let (_, mut mirrored) = needle_artifact_fixture("needle-gpu");
        let mirror = SourceRef {
            kind: "huggingface".to_owned(),
            repo: "TracNetwork/needle-release".to_owned(),
            revision: "c".repeat(40),
            publisher_key: None,
        };
        mirrored.upstream_source = Some(mirrored.source.clone());
        mirrored.source = mirror.clone();
        for (sidecar_name, _, repo, revision) in NEEDLE_REQUIRED_SIDECARS {
            let sidecar = mirrored.sidecars.get_mut(*sidecar_name).unwrap();
            sidecar.upstream_source = Some(SourceRef {
                kind: "huggingface".to_owned(),
                repo: (*repo).to_owned(),
                revision: (*revision).to_owned(),
                publisher_key: None,
            });
            sidecar.source = mirror.clone();
        }
        mirrored
            .sidecars
            .get_mut("needle_modeling_code")
            .unwrap()
            .source
            .revision = "d".repeat(40);
        errors.clear();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &mirrored,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| error.contains("mirrored Needle sidecar needle_modeling_code")));
    }

    #[test]
    fn needle_catalog_validation_rejects_missing_sidecar() {
        let (model, mut artifact) = needle_artifact_fixture("needle-cpu");
        artifact.sidecars.remove("needle_tokenizer_model");
        let mut errors = Vec::new();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &artifact,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| error.contains("needs sidecar needle_tokenizer_model")));
    }

    #[test]
    fn needle_catalog_validation_rejects_extra_sidecar() {
        let (model, mut artifact) = needle_artifact_fixture("needle-gpu");
        artifact.sidecars.insert(
            "needle_provider_code".to_owned(),
            CatalogArtifactSidecar {
                source: artifact.source.clone(),
                upstream_source: None,
                path: "provider.py".to_owned(),
                artifact_root: "d".repeat(64),
                artifact_root_kind: "blake3_merkle_v1".to_owned(),
                weights_bytes: 1,
                source_sha256: "e".repeat(64),
            },
        );
        let mut errors = Vec::new();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &artifact,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| error.contains("unapproved sidecar needle_provider_code")));
    }

    #[test]
    fn sulphur_artifact_requires_a_fixed_signed_runtime_manifest() {
        let mut model = verification_test_model(
            "admin/sulphur@gguf",
            DEFAULT_MODEL_CLASS,
            "llama.cpp",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::from([("fixture".to_owned(), "a".repeat(64))]),
                token_prefixes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([(
                        "fixed-text".to_owned(),
                        vec![1; MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS],
                    )]),
                )]),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let artifact = model.artifacts.get_mut("fixture").unwrap();
        artifact.engine = "sulphur".to_owned();
        artifact.path = "transformer-q4_k_m.gguf".to_owned();
        artifact.sidecars.insert(
            SULPHUR_MANIFEST_SIDECAR.to_owned(),
            CatalogArtifactSidecar {
                source: artifact.source.clone(),
                upstream_source: None,
                path: SULPHUR_CUDA_MANIFEST_PATH.to_owned(),
                artifact_root: "b".repeat(64),
                artifact_root_kind: "blake3_merkle_v1".to_owned(),
                weights_bytes: 2,
                source_sha256: "c".repeat(64),
            },
        );
        for (sidecar_name, path) in [
            (
                SULPHUR_PROMPT_ENHANCER_MODEL_SIDECAR,
                SULPHUR_PROMPT_ENHANCER_MODEL_PATH,
            ),
            (
                SULPHUR_PROMPT_ENHANCER_PROJECTOR_SIDECAR,
                SULPHUR_PROMPT_ENHANCER_PROJECTOR_PATH,
            ),
        ] {
            artifact.sidecars.insert(
                sidecar_name.to_owned(),
                CatalogArtifactSidecar {
                    source: artifact.source.clone(),
                    upstream_source: None,
                    path: path.to_owned(),
                    artifact_root: "d".repeat(64),
                    artifact_root_kind: "blake3_merkle_v1".to_owned(),
                    weights_bytes: 2,
                    source_sha256: "e".repeat(64),
                },
            );
        }

        let mut errors = Vec::new();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            model.artifacts.get("fixture").unwrap(),
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:#?}");

        let mut missing = model.artifacts["fixture"].clone();
        missing.sidecars.remove(SULPHUR_MANIFEST_SIDECAR);
        errors.clear();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &missing,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| { error.contains("needs sidecar sulphur_runtime_manifest") }));

        let mut wrong_path = model.artifacts["fixture"].clone();
        wrong_path
            .sidecars
            .get_mut(SULPHUR_MANIFEST_SIDECAR)
            .unwrap()
            .path = "runtime.json".to_owned();
        errors.clear();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &wrong_path,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| { error.contains("must use path mayhem-sulphur-runtime.json") }));

        let mut mlx = model.artifacts["fixture"].clone();
        mlx.path = "sulphur/transformer-distilled.safetensors".to_owned();
        mlx.sidecars.get_mut(SULPHUR_MANIFEST_SIDECAR).unwrap().path =
            SULPHUR_MLX_MANIFEST_PATH.to_owned();
        errors.clear();
        validate_artifact(&model.model_id, &model.tier, "fixture", &mlx, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut mlx_at_root = mlx.clone();
        mlx_at_root.path = "transformer-distilled.safetensors".to_owned();
        errors.clear();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &mlx_at_root,
            &mut errors,
        );
        assert!(errors
            .iter()
            .any(|error| { error.contains("must be inside its signed artifact directory") }));

        let mut nested_primary = model.artifacts["fixture"].clone();
        nested_primary.path = "transformer/weights.gguf".to_owned();
        errors.clear();
        validate_artifact(
            &model.model_id,
            &model.tier,
            "fixture",
            &nested_primary,
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|error| error
                    .contains("GGUF primary artifact must be at the signed bundle root"))
        );
    }

    #[test]
    fn model_min_app_version_must_be_semver_when_present() {
        let mut model = verification_test_model(
            "admin/model@4bit",
            DEFAULT_MODEL_CLASS,
            "llama.cpp",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::from([("fixture".to_owned(), "a".repeat(64))]),
                token_prefixes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([(
                        "fixed-text".to_owned(),
                        vec![1; MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS],
                    )]),
                )]),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        model.min_app_version = Some("0.1.0".to_owned());
        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(
            !errors.iter().any(|error| error.contains("min_app_version")),
            "{errors:?}"
        );

        model.min_app_version = Some("next".to_owned());
        errors.clear();
        validate_model(&model, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("min_app_version must be a semantic version")));
    }

    #[test]
    fn future_models_keep_structural_validation_without_requiring_known_engines() {
        let mut model = verification_test_model(
            "admin/future-model",
            DEFAULT_MODEL_CLASS,
            "future-engine",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::from([("fixture".to_owned(), "a".repeat(64))]),
                token_prefixes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([(
                        "fixed-text".to_owned(),
                        vec![1; MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS],
                    )]),
                )]),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("unsupported engine future-engine")));

        model.min_app_version = Some("9999.0.0".to_owned());
        errors.clear();
        validate_model(&model, &mut errors);
        assert!(
            !errors
                .iter()
                .any(|error| error.contains("unsupported engine future-engine")),
            "{errors:?}"
        );

        model.artifacts.get_mut("fixture").unwrap().path.clear();
        errors.clear();
        validate_model(&model, &mut errors);
        assert!(
            errors
                .iter()
                .any(|error| error.contains("path is required")),
            "future models must still receive generic structural validation: {errors:?}"
        );
    }

    #[test]
    fn laya_is_a_supported_catalog_engine() {
        let model = verification_test_model(
            "admin/decision@fixture",
            MODEL_CLASS_DECISION,
            "laya",
            CanaryRef {
                set_id: "canary-decision-v1".to_owned(),
                match_min: 1.0,
                verification_method: VERIFICATION_DECISION_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(
            !errors
                .iter()
                .any(|error| error.contains("unsupported engine laya")),
            "{errors:?}"
        );
    }

    #[test]
    fn deepseek_signer_keeps_thinking_defaults_in_the_preset_descriptor() {
        let surface: Value = serde_json::from_str(include_str!(
            "../../../catalog/drafts/deepseek-v4.1-flash-1017-iq2-xxs/model-surface.json"
        ))
        .unwrap();
        let mut model = verification_test_model(
            crate::managed_openai_compatible::deepseek::MODEL_ID,
            DEFAULT_MODEL_CLASS,
            "openai-compatible",
            serde_json::from_value(surface["canary"].clone()).unwrap(),
        );
        model.adapter = serde_json::from_value(surface["adapter"].clone()).unwrap();
        model.caps = serde_json::from_value(surface["caps"].clone()).unwrap();
        model.speciality_assessment =
            serde_json::from_value(surface["speciality_assessment"].clone()).unwrap();
        for descriptor in &mut model.adapter.specialities {
            for level in &mut descriptor.levels {
                level.default_max_output_tokens = Some(4096);
            }
        }
        model.artifacts.clear();
        let mut errors = Vec::new();
        validate_model_specialities(&model, &mut errors);
        validate_endpoint_families(&model, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");

        let contract = &mut model.adapter.endpoint_families[0];
        contract
            .request_attribute_specs
            .get_mut("reasoning_effort")
            .unwrap()
            .default = Some(serde_json::json!("high"));
        validate_endpoint_families(&model, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("without request defaults")));

        model.model_id = "other/model".to_owned();
        errors.clear();
        validate_endpoint_families(&model, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("unknown request attribute chat_template_kwargs")));
    }

    #[test]
    fn qwen4_signer_preserves_the_native_effort_omission_in_the_reviewed_contract() {
        let surface: Value = serde_json::from_str(include_str!(
            "../../../catalog/drafts/qwen4-35b-a3b-uncensored/model-surface.json"
        ))
        .unwrap();
        let mut model = verification_test_model(
            QWEN4_GB10_MODEL_ID,
            DEFAULT_MODEL_CLASS,
            "openai-compatible",
            serde_json::from_value(surface["canary"].clone()).unwrap(),
        );
        model.adapter = serde_json::from_value(surface["adapter"].clone()).unwrap();
        model.caps = serde_json::from_value(surface["caps"].clone()).unwrap();
        model.speciality_assessment =
            serde_json::from_value(surface["speciality_assessment"].clone()).unwrap();
        // The builder adds an operator output budget after loading the surface.
        for descriptor in &mut model.adapter.specialities {
            if descriptor.name == "reasoning_effort" {
                for level in &mut descriptor.levels {
                    level.default_max_output_tokens = Some(4096);
                }
            }
        }
        // This test checks request-contract validation independent of proof availability.
        model.artifacts.clear();
        let check = |model: &CatalogModel| {
            let mut errors = Vec::new();
            validate_model_specialities(model, &mut errors);
            errors
        };
        assert!(check(&model).is_empty(), "{:?}", check(&model));
        let endpoint_errors = |model: &CatalogModel| {
            let mut errors = Vec::new();
            validate_endpoint_families(model, &mut errors);
            errors
        };
        assert!(
            endpoint_errors(&model).is_empty(),
            "{:?}",
            endpoint_errors(&model)
        );

        let responses = model
            .adapter
            .endpoint_families
            .iter()
            .position(|contract| contract.family == mayhem_proto::ENDPOINT_OPENAI_RESPONSES)
            .unwrap();
        let endpoint = &model.adapter.endpoint_families[responses];
        let mut widened = model.clone();
        widened.adapter.endpoint_families[responses]
            .request_attribute_specs
            .get_mut("repeat_penalty")
            .unwrap()
            .maximum = Some(11.0);
        assert!(endpoint_errors(&widened)
            .iter()
            .any(|error| error.contains("repeat_penalty widens the task-standard maximum")));
        for (fields, expected) in [
            (serde_json::json!({}), Ok(None)),
            (
                serde_json::json!({"enable_thinking":false}),
                Ok(Some("off")),
            ),
            (
                serde_json::json!({"reasoning_effort":"high"}),
                Ok(Some("high")),
            ),
            (
                serde_json::json!({"reasoning":{"effort":"low"}}),
                Ok(Some("low")),
            ),
            (
                serde_json::json!({"reasoning_effort":"off","enable_thinking":false}),
                Ok(Some("off")),
            ),
            (
                serde_json::json!({"reasoning_effort":"high","enable_thinking":false}),
                Err("enable_thinking conflicts with reasoning_effort"),
            ),
            (
                serde_json::json!({"reasoning_effort":"high","reasoning":{"effort":"low"}}),
                Err("reasoning_effort conflicts with reasoning.effort"),
            ),
        ] {
            let mut raw = serde_json::json!({"model":QWEN4_GB10_MODEL_ID,"input":"Fixture"});
            raw.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let request =
                mayhem_proto::materialize_endpoint_request_defaults(endpoint, &raw).unwrap();
            let effort = mayhem_proto::qwen4_reasoning_effort(
                request.get("reasoning_effort").and_then(Value::as_str),
                request.pointer("/reasoning/effort").and_then(Value::as_str),
                request.get("enable_thinking").and_then(Value::as_bool),
            );
            assert_eq!(effort, expected, "{raw}");
        }

        for (path, default) in [
            ("reasoning_effort", serde_json::json!("high")),
            ("reasoning.effort", serde_json::json!("high")),
            ("enable_thinking", Value::Bool(true)),
            ("reasoning", serde_json::json!({"effort":"high"})),
        ] {
            let mut invalid = model.clone();
            invalid.adapter.endpoint_families[responses]
                .request_attribute_specs
                .get_mut(path)
                .unwrap()
                .default = Some(default);
            assert!(
                check(&invalid)
                    .iter()
                    .any(|error| error.contains("optional without request defaults")),
                "{path}"
            );
        }
        let mut required = model.clone();
        required.adapter.endpoint_families[responses]
            .required_request_attributes
            .push("reasoning_effort".to_owned());
        assert!(check(&required)
            .iter()
            .any(|error| error.contains("optional without request defaults")));

        let mut explicit = model.clone();
        let completions = explicit
            .adapter
            .endpoint_families
            .iter_mut()
            .find(|contract| contract.family == mayhem_proto::ENDPOINT_OPENAI_COMPLETIONS)
            .unwrap();
        completions
            .request_attribute_specs
            .get_mut("reasoning_effort")
            .unwrap()
            .default = Some(serde_json::json!("high"));
        let preserve = explicit.adapter.endpoint_families[responses]
            .request_attribute_specs
            .get_mut("preserve_thinking")
            .unwrap();
        preserve.default = Some(Value::Bool(true));
        assert!(check(&explicit).is_empty(), "{:?}", check(&explicit));
        let preserve = explicit.adapter.endpoint_families[responses]
            .request_attribute_specs
            .get_mut("preserve_thinking")
            .unwrap();
        preserve.default = Some(Value::Bool(false));
        assert!(check(&explicit)
            .iter()
            .any(|error| error.contains("speciality preserve_thinking request spec")));
        let preserve = explicit.adapter.endpoint_families[responses]
            .request_attribute_specs
            .get_mut("preserve_thinking")
            .unwrap();
        preserve.default = None;
        preserve
            .calibration_values
            .retain(|value| *value != Value::Bool(false));
        assert!(check(&explicit)
            .iter()
            .any(|error| error.contains("speciality preserve_thinking request spec")));

        model.adapter.chat_template_id = "qwen3.5-instruct".to_owned();
        assert!(endpoint_errors(&model).iter().any(|error| error
            .contains("openai_responses declares unknown request attribute enable_thinking")));
        let existing_errors = check(&model);
        for field in ["reasoning_effort", "preserve_thinking"] {
            assert!(existing_errors
                .iter()
                .any(|error| error.contains(&format!("speciality {field} request spec"))));
        }
    }

    #[test]
    fn speciality_catalog_validation_requires_complete_per_artifact_levels() {
        let mut model = verification_test_model(
            "admin/model@4bit",
            DEFAULT_MODEL_CLASS,
            "llama.cpp",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::from([("fixture".to_owned(), "a".repeat(64))]),
                token_prefixes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([(
                        "fixed-text".to_owned(),
                        vec![1; MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS],
                    )]),
                )]),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let descriptor = ModelSpecialityDescriptor {
            name: "reasoning_effort".to_owned(),
            mechanism: "enum".to_owned(),
            default_level: "low".to_owned(),
            levels: vec![
                mayhem_proto::ModelSpecialityLevel {
                    name: "low".to_owned(),
                    rank: 0,
                    native_value: Value::String("low".to_owned()),
                    default_max_output_tokens: Some(8),
                    max_reasoning_tokens: Some(4),
                },
                mayhem_proto::ModelSpecialityLevel {
                    name: "high".to_owned(),
                    rank: 1,
                    native_value: Value::String("high".to_owned()),
                    default_max_output_tokens: Some(32),
                    max_reasoning_tokens: Some(24),
                },
            ],
            calibration_modalities: Vec::new(),
            research_evidence: vec!["pinned family documentation".to_owned()],
        };
        for contract in &mut model.adapter.endpoint_families {
            contract
                .request_attributes
                .push("reasoning_effort".to_owned());
            let mut spec = mayhem_proto::EndpointAttributeSpec::new(EndpointValueType::String);
            spec.default = Some(Value::String("low".to_owned()));
            spec.enum_values = vec![
                Value::String("low".to_owned()),
                Value::String("high".to_owned()),
            ];
            spec.calibration_values = spec.enum_values.clone();
            contract
                .request_attribute_specs
                .insert("reasoning_effort".to_owned(), spec);
            contract.speciality_mappings.insert(
                "reasoning_effort".to_owned(),
                mayhem_proto::EndpointSpecialityMapping {
                    request_path: "reasoning_effort".to_owned(),
                    target: EndpointSpecialityTarget::ChatTemplateKwarg,
                    native_path: "reasoning_effort".to_owned(),
                    selector: EndpointSpecialitySelector::Exact,
                },
            );
        }
        model.adapter.specialities = vec![descriptor];
        model.speciality_assessment.detected = vec!["reasoning_effort".to_owned()];
        model.speciality_assessment.evidence = vec!["pinned family documentation".to_owned()];
        model.speciality_assessment.calibrated.insert(
            "fixture".to_owned(),
            BTreeMap::from([(
                "reasoning_effort".to_owned(),
                BTreeMap::from([
                    (
                        "low".to_owned(),
                        CatalogSpecialityCalibration {
                            fingerprint: "b".repeat(64),
                            verification_method: None,
                            token_prefixes: BTreeMap::from([(
                                "fixed-text".to_owned(),
                                vec![1; MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS],
                            )]),
                            output_tokens_min: 8,
                            output_tokens_max: 8,
                            reasoning_tokens_min: 2,
                            reasoning_tokens_max: 2,
                        },
                    ),
                    (
                        "high".to_owned(),
                        CatalogSpecialityCalibration {
                            fingerprint: "c".repeat(64),
                            verification_method: None,
                            token_prefixes: BTreeMap::from([(
                                "fixed-text".to_owned(),
                                vec![2; MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS],
                            )]),
                            output_tokens_min: 24,
                            output_tokens_max: 24,
                            reasoning_tokens_min: 16,
                            reasoning_tokens_max: 16,
                        },
                    ),
                ]),
            )]),
        );
        let legacy_artifact = model.artifacts["fixture"].clone();
        assert!(legacy_artifact.speciality_levels.is_none());
        assert!(serde_json::to_value(&legacy_artifact)
            .unwrap()
            .get("speciality_levels")
            .is_none());

        let mut subset_artifact = legacy_artifact;
        subset_artifact.artifact_root = "d".repeat(64);
        subset_artifact.speciality_levels = Some(BTreeMap::from([(
            "reasoning_effort".to_owned(),
            vec!["low".to_owned()],
        )]));
        model
            .artifacts
            .insert("fixture-low-only".to_owned(), subset_artifact);
        let low_calibration =
            model.speciality_assessment.calibrated["fixture"]["reasoning_effort"]["low"].clone();
        model.speciality_assessment.calibrated.insert(
            "fixture-low-only".to_owned(),
            BTreeMap::from([(
                "reasoning_effort".to_owned(),
                BTreeMap::from([("low".to_owned(), low_calibration)]),
            )]),
        );

        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(
            !errors.iter().any(|error| error.contains("speciality")),
            "{errors:?}"
        );

        let high_calibration =
            model.speciality_assessment.calibrated["fixture"]["reasoning_effort"]["high"].clone();
        model
            .speciality_assessment
            .calibrated
            .get_mut("fixture-low-only")
            .unwrap()
            .get_mut("reasoning_effort")
            .unwrap()
            .insert("high".to_owned(), high_calibration);
        errors.clear();
        validate_model(&model, &mut errors);
        assert!(errors.iter().any(|error| {
            error.contains("fixture-low-only/reasoning_effort/high")
                && error.contains("not supported")
        }));
        model
            .speciality_assessment
            .calibrated
            .get_mut("fixture-low-only")
            .unwrap()
            .get_mut("reasoning_effort")
            .unwrap()
            .remove("high");

        model
            .artifacts
            .get_mut("fixture-low-only")
            .unwrap()
            .speciality_levels = Some(BTreeMap::from([(
            "reasoning_effort".to_owned(),
            vec!["high".to_owned()],
        )]));
        errors.clear();
        validate_model(&model, &mut errors);
        assert!(errors.iter().any(|error| {
            error.contains("fixture-low-only") && error.contains("must include default level low")
        }));
        for (levels, expected) in [
            (
                BTreeMap::from([("unknown_speciality".to_owned(), vec!["low".to_owned()])]),
                "references unknown speciality unknown_speciality",
            ),
            (
                BTreeMap::from([(
                    "reasoning_effort".to_owned(),
                    vec!["low".to_owned(), "low".to_owned()],
                )]),
                "duplicates level low",
            ),
            (
                BTreeMap::from([(
                    "reasoning_effort".to_owned(),
                    vec!["low".to_owned(), "unknown".to_owned()],
                )]),
                "references unknown level unknown",
            ),
        ] {
            model
                .artifacts
                .get_mut("fixture-low-only")
                .unwrap()
                .speciality_levels = Some(levels);
            errors.clear();
            validate_model(&model, &mut errors);
            assert!(
                errors.iter().any(|error| error.contains(expected)),
                "missing {expected:?} in {errors:?}"
            );
        }
        model
            .artifacts
            .get_mut("fixture-low-only")
            .unwrap()
            .speciality_levels = Some(BTreeMap::from([(
            "reasoning_effort".to_owned(),
            vec!["low".to_owned()],
        )]));

        model
            .speciality_assessment
            .calibrated
            .get_mut("fixture")
            .unwrap()
            .get_mut("reasoning_effort")
            .unwrap()
            .remove("high");
        errors.clear();
        validate_model(&model, &mut errors);
        assert!(errors.iter().any(|error| {
            error.contains("speciality calibration") && error.contains("missing level high")
        }));
    }

    #[test]
    fn launch_source_metadata_requires_merkle_root_and_source_sha() {
        let mut model = CatalogModel {
            model_id: "admin/model@4bit".to_owned(),
            model_class: DEFAULT_MODEL_CLASS.to_owned(),
            family: "admin".to_owned(),
            params_b: 4.0,
            tier: "launch".to_owned(),
            min_app_version: None,
            provenance: Provenance {
                source: SourceRef {
                    kind: "huggingface".to_owned(),
                    repo: "admin/source".to_owned(),
                    revision: "1".repeat(40),
                    publisher_key: None,
                },
                conversion: Vec::new(),
                license: "apache-2.0".to_owned(),
                license_sha256: "a".repeat(64),
            },
            artifacts: BTreeMap::new(),
            caps: CatalogCaps {
                tools: true,
                json: true,
                ctx_max: 1024,
                vision: false,
                image: false,
                video: false,
                audio: false,
                output_modality: Some("text".to_owned()),
                output_modalities: vec!["text".to_owned()],
            },
            requirements: CatalogRequirements {
                min_ram_gb: 8,
                min_vram_gb_full_offload: 0,
                cpu_flags: Vec::new(),
                backends: vec!["llama.cpp".to_owned()],
            },
            adapter: CatalogAdapter::default(),
            modality_assessment: CatalogModalityAssessment {
                detected: vec!["text".to_owned()],
                evidence: vec!["test fixture".to_owned()],
                calibrated_fingerprints: BTreeMap::new(),
                resource_profiles: BTreeMap::new(),
            },
            speciality_assessment: CatalogSpecialityAssessment {
                evidence: vec!["test fixture researched: no model specialities".to_owned()],
                ..CatalogSpecialityAssessment::default()
            },
            sampling: CatalogSamplingProfile::default(),
            workflow: None,
            workflow_media: None,
            canary: CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
            price_ref_au: PriceRef {
                denom: "au_usd".to_owned(),
                in_per_1k: 1,
                out_per_1k: 1,
                per_req_au: 0,
                min_session_au: 0,
                rate_map: Vec::new(),
            },
        };
        let mut artifact = CatalogArtifact {
            engine: "llama.cpp".to_owned(),
            openai_compatible: None,
            stable_diffusion_cpp: None,
            mlx_runtime: mayhem_engine::MlxRuntimeConfig::default(),
            kv_cache: None,
            speciality_levels: None,
            source: SourceRef {
                kind: "huggingface".to_owned(),
                repo: "admin/model".to_owned(),
                revision: "2".repeat(40),
                publisher_key: None,
            },
            upstream_source: None,
            path: "model.gguf".to_owned(),
            artifact_root: "b".repeat(64),
            artifact_root_kind: "blake3_descriptor_until_p2_4".to_owned(),
            weights_bytes: 1,
            source_sha256: None,
            tokenizer_sha256: None,
            chat_template_sha256: None,
            min_compute_cap: None,
            download_check: false,
            notes: None,
            sidecars: BTreeMap::new(),
        };

        let errors = launch_source_metadata_errors(&model, "gguf-q4_k_m", &artifact);
        assert_eq!(errors.len(), 2);
        assert!(errors
            .iter()
            .any(|error| error.contains("artifact_root_kind must be blake3_merkle_v1")));
        assert!(errors
            .iter()
            .any(|error| error.contains("source_sha256 is required")));

        artifact.artifact_root_kind = "blake3_merkle_v1".to_owned();
        artifact.source_sha256 = Some("c".repeat(64));
        model
            .artifacts
            .insert("gguf-q4_k_m".to_owned(), artifact.clone());
        assert!(launch_source_metadata_errors(&model, "gguf-q4_k_m", &artifact).is_empty());
    }

    #[test]
    fn canary_verification_descriptor_is_class_specific() {
        let text = verification_test_model(
            "admin/text@fixture",
            DEFAULT_MODEL_CLASS,
            "llama.cpp",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::from([("fixture".to_owned(), "a".repeat(64))]),
                token_prefixes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([(
                        "fixed-text".to_owned(),
                        vec![1; MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS],
                    )]),
                )]),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let mut errors = Vec::new();
        validate_model(&text, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let image = verification_test_model(
            "admin/image@fixture",
            "image-generation",
            "stable-diffusion.cpp",
            CanaryRef {
                set_id: "canary-image-v1".to_owned(),
                match_min: 0.95,
                verification_method: VERIFICATION_SEED_PERCEPTUAL_HASH.to_owned(),
                verification_tolerance_bps: Some(500),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([("fixed-image".to_owned(), "f".repeat(16))]),
                )]),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let mut errors = Vec::new();
        validate_model(&image, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut invalid_image = image.clone();
        invalid_image.canary.verification_method = VERIFICATION_TOKEN_FINGERPRINT.to_owned();
        invalid_image.canary.verification_tolerance_bps = None;
        invalid_image.canary.fingerprints =
            BTreeMap::from([("fixture".to_owned(), "b".repeat(64))]);
        invalid_image.canary.token_prefixes = BTreeMap::from([(
            "fixture".to_owned(),
            BTreeMap::from([("fixed-image".to_owned(), vec![4, 5, 6])]),
        )]);
        invalid_image.canary.perceptual_hashes = BTreeMap::new();
        let mut errors = Vec::new();
        validate_model(&invalid_image, &mut errors);
        assert!(errors.iter().any(|error| error.contains(
            "canary.verification_method token_fingerprint is not allowed for model_class image-generation"
        )));

        let mut missing_tolerance = image.clone();
        missing_tolerance.canary.verification_tolerance_bps = None;
        let mut errors = Vec::new();
        validate_model(&missing_tolerance, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("requires verification_tolerance_bps")));

        let embedding = verification_test_model(
            "admin/embedding@fixture",
            MODEL_CLASS_EMBEDDING,
            "llama.cpp",
            CanaryRef {
                set_id: "canary-embedding-v1".to_owned(),
                match_min: 0.98,
                verification_method: VERIFICATION_EMBEDDING_COSINE.to_owned(),
                verification_tolerance_bps: Some(25),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([("fixed-embedding".to_owned(), vec![0.1, 0.2, 0.3])]),
                )]),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let mut errors = Vec::new();
        validate_model(&embedding, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut attested_embedding = embedding.clone();
        attested_embedding.canary.verification_method =
            VERIFICATION_ATTESTATION_OF_COMPUTE.to_owned();
        attested_embedding.canary.verification_tolerance_bps = None;
        attested_embedding.canary.embedding_vectors.clear();
        let mut errors = Vec::new();
        validate_model(&attested_embedding, &mut errors);
        assert!(errors.iter().any(|error| {
            error.contains(
                "launch model_class embedding requires output canary method embedding_cosine",
            )
        }));

        let stt = verification_test_model(
            "admin/stt@fixture",
            MODEL_CLASS_STT,
            "whisper.cpp",
            CanaryRef {
                set_id: "canary-stt-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TRANSCRIPT_MATCH.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([("fixed-audio".to_owned(), "hello mayhem".to_owned())]),
                )]),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let mut errors = Vec::new();
        validate_model(&stt, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let audio = verification_test_model(
            "admin/music@fixture",
            MODEL_CLASS_MUSIC_GENERATION,
            "piper",
            CanaryRef {
                set_id: "canary-music-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_AUDIO_FINGERPRINT.to_owned(),
                verification_tolerance_bps: Some(1_000),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([(
                        "fixed-audio".to_owned(),
                        format!("audiospec-v1:1000:{}", "01".repeat(256)),
                    )]),
                )]),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let mut errors = Vec::new();
        validate_model(&audio, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut unknown_marker = audio.clone();
        unknown_marker
            .adapter
            .endpoint_families
            .iter_mut()
            .find(|contract| contract.family == mayhem_proto::ENDPOINT_MAYHEM_MUSIC_GENERATIONS)
            .unwrap()
            .request_attribute_specs
            .get_mut("source_audio.data")
            .unwrap()
            .calibration_values = vec![Value::String("$UNKNOWN_AUDIO_FIXTURE".to_owned())];
        let mut errors = Vec::new();
        validate_model(&unknown_marker, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("has invalid declared test value")));

        let mut attested_audio = audio.clone();
        attested_audio.canary.verification_method = VERIFICATION_ATTESTATION_OF_COMPUTE.to_owned();
        attested_audio.canary.audio_fingerprints.clear();
        let mut errors = Vec::new();
        validate_model(&attested_audio, &mut errors);
        assert!(errors.iter().any(|error| {
            error.contains(
                "launch model_class music-generation requires output canary method audio_fingerprint"
            )
        }));
    }

    #[test]
    fn launch_video_requires_decoded_av_fingerprint_and_rejects_image_hash_method() {
        let mut video = verification_test_model(
            "admin/video@fixture",
            MODEL_CLASS_VIDEO_GENERATION,
            "sulphur",
            CanaryRef {
                set_id: "canary-video-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_VIDEO_AV_FINGERPRINT.to_owned(),
                verification_tolerance_bps: Some(1_000),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([("fixed-video".to_owned(), test_video_av_fingerprint())]),
                )]),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let mut errors = Vec::new();
        validate_canary_verification(&video, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        video.canary.verification_method = VERIFICATION_SEED_PERCEPTUAL_HASH.to_owned();
        video.canary.video_fingerprints.clear();
        video.canary.perceptual_hashes = BTreeMap::from([(
            "fixture".to_owned(),
            BTreeMap::from([("fixed-video".to_owned(), "f".repeat(16))]),
        )]);
        let mut errors = Vec::new();
        validate_canary_verification(&video, &mut errors);
        assert!(errors.iter().any(|error| error.contains(
            "canary.verification_method seed_perceptual_hash is not allowed for model_class video-generation"
        )));
        assert!(errors.iter().any(|error| {
            error.contains(
            "launch model_class video-generation requires output canary method video_av_fingerprint"
        )
        }));
    }

    #[test]
    fn artifact_kv_cache_profile_is_validated_as_signed_runtime_data() {
        let mut artifact = CatalogArtifact {
            engine: "llama.cpp".to_owned(),
            openai_compatible: None,
            stable_diffusion_cpp: None,
            mlx_runtime: mayhem_engine::MlxRuntimeConfig::default(),
            kv_cache: Some(CatalogKvCacheProfile {
                dtype: "q4_0".to_owned(),
                bits: 4,
                group_size: 32,
                quantized_start_tokens: 0,
                full_attention_layers: 16,
                total_layers: 64,
                bytes_per_token: 18_432,
                measurement_source: "exact runtime allocation and model configuration".to_owned(),
            }),
            speciality_levels: None,
            source: SourceRef {
                kind: "huggingface".to_owned(),
                repo: "admin/model".to_owned(),
                revision: "2".repeat(40),
                publisher_key: None,
            },
            upstream_source: None,
            path: "model.gguf".to_owned(),
            artifact_root: "b".repeat(64),
            artifact_root_kind: "blake3_merkle_v1".to_owned(),
            weights_bytes: 1,
            source_sha256: Some("c".repeat(64)),
            tokenizer_sha256: None,
            chat_template_sha256: None,
            min_compute_cap: None,
            download_check: false,
            notes: None,
            sidecars: BTreeMap::new(),
        };

        let mut errors = Vec::new();
        validate_artifact("admin/model", "launch", "gguf", &artifact, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut unavailable = artifact.clone();
        unavailable.engine = "diffusers".to_owned();
        let mut unavailable_errors = Vec::new();
        validate_artifact(
            "admin/model",
            "launch",
            "diffusers",
            &unavailable,
            &mut unavailable_errors,
        );
        assert!(unavailable_errors
            .iter()
            .any(|error| error.contains("unsupported engine diffusers")));

        artifact.engine = "mlx".to_owned();
        artifact.kv_cache.as_mut().expect("KV-cache profile").dtype = "q4".to_owned();
        artifact
            .kv_cache
            .as_mut()
            .expect("KV-cache profile")
            .group_size = 64;
        let mut mlx_errors = Vec::new();
        validate_artifact(
            "admin/model",
            "launch",
            "mlx-2bit",
            &artifact,
            &mut mlx_errors,
        );
        assert!(mlx_errors.is_empty(), "{mlx_errors:#?}");

        artifact.kv_cache.as_mut().expect("KV-cache profile").bits = 8;
        validate_artifact(
            "admin/model",
            "launch",
            "mlx-2bit",
            &artifact,
            &mut mlx_errors,
        );
        assert!(mlx_errors
            .iter()
            .any(|error| error.contains("requires bits=4")));

        artifact.engine = "vllm".to_owned();
        let profile = artifact.kv_cache.as_mut().expect("KV-cache profile");
        profile.dtype = "fp8".to_owned();
        profile.bits = 8;
        profile.group_size = 1;
        profile.quantized_start_tokens = 0;
        artifact.min_compute_cap = Some("12.0".to_owned());
        for (name, path) in [
            ("vllm_config", "config.json"),
            ("vllm_tokenizer_json", "tokenizer.json"),
            ("vllm_tokenizer_config", "tokenizer_config.json"),
        ] {
            let mut sidecar = artifact.clone();
            sidecar.path = path.to_owned();
            artifact.sidecars.insert(
                name.to_owned(),
                CatalogArtifactSidecar {
                    source: sidecar.source,
                    upstream_source: None,
                    path: sidecar.path,
                    artifact_root: "d".repeat(64),
                    artifact_root_kind: "blake3_merkle_v1".to_owned(),
                    weights_bytes: 1,
                    source_sha256: "e".repeat(64),
                },
            );
        }
        for (dtype, bits) in [
            ("float16", 16),
            ("bfloat16", 16),
            ("fp8", 8),
            ("fp8_e4m3", 8),
            ("fp8_e5m2", 8),
            ("fp8_inc", 8),
            ("fp8_ds_mla", 8),
            ("int8_per_token_head", 8),
            ("fp8_per_token_head", 8),
            ("nvfp4", 4),
            ("turboquant_4bit_nc", 4),
            ("turboquant_3bit_nc", 3),
        ] {
            let profile = artifact.kv_cache.as_mut().expect("KV-cache profile");
            profile.dtype = dtype.to_owned();
            profile.bits = bits;
            let mut vllm_errors = Vec::new();
            validate_artifact(
                "admin/model",
                "launch",
                "nvfp4",
                &artifact,
                &mut vllm_errors,
            );
            assert!(vllm_errors.is_empty(), "{dtype}: {vllm_errors:#?}");
        }

        let profile = artifact.kv_cache.as_mut().expect("KV-cache profile");
        profile.dtype = "float16".to_owned();
        profile.bits = 8;
        let mut wrong_bits_errors = Vec::new();
        validate_artifact(
            "admin/model",
            "launch",
            "nvfp4",
            &artifact,
            &mut wrong_bits_errors,
        );
        assert!(wrong_bits_errors
            .iter()
            .any(|error| error.contains("vLLM KV-cache dtype float16 requires bits=16")));

        let profile = artifact.kv_cache.as_mut().expect("KV-cache profile");
        profile.dtype = "auto".to_owned();
        profile.bits = 16;
        let mut ambiguous_dtype_errors = Vec::new();
        validate_artifact(
            "admin/model",
            "launch",
            "nvfp4",
            &artifact,
            &mut ambiguous_dtype_errors,
        );
        assert!(ambiguous_dtype_errors
            .iter()
            .any(|error| error.contains("unsupported vLLM KV-cache dtype auto")));

        for dtype in ["turboquant_k8v4", "turboquant_k3v4_nc", "q4_0"] {
            let profile = artifact.kv_cache.as_mut().expect("KV-cache profile");
            profile.dtype = dtype.to_owned();
            profile.bits = 4;
            let mut unsupported_dtype_errors = Vec::new();
            validate_artifact(
                "admin/model",
                "launch",
                "nvfp4",
                &artifact,
                &mut unsupported_dtype_errors,
            );
            assert!(unsupported_dtype_errors
                .iter()
                .any(|error| error.contains(&format!("unsupported vLLM KV-cache dtype {dtype}"))));
        }

        let profile = artifact.kv_cache.as_mut().expect("KV-cache profile");
        profile.dtype = "fp8".to_owned();
        profile.bits = 8;
        profile.group_size = 64;
        let mut vllm_errors = Vec::new();
        validate_artifact(
            "admin/model",
            "launch",
            "nvfp4",
            &artifact,
            &mut vllm_errors,
        );
        assert!(vllm_errors
            .iter()
            .any(|error| error.contains("vLLM KV-cache group_size must be 1")));

        artifact.sidecars.clear();
        artifact.kv_cache.as_mut().expect("KV-cache profile").bits = 4;
        artifact.engine = "llama.cpp".to_owned();
        artifact.kv_cache.as_mut().expect("KV-cache profile").dtype = "q4_0".to_owned();
        artifact
            .kv_cache
            .as_mut()
            .expect("KV-cache profile")
            .group_size = 32;

        artifact.mlx_runtime.multimodal = true;
        let mut runtime_errors = Vec::new();
        validate_artifact(
            "admin/model",
            "launch",
            "gguf",
            &artifact,
            &mut runtime_errors,
        );
        assert!(runtime_errors
            .iter()
            .any(|error| error.contains("MLX multimodal runtime semantics")));
        artifact.mlx_runtime.multimodal = false;

        artifact
            .kv_cache
            .as_mut()
            .expect("KV-cache profile")
            .full_attention_layers = 65;
        validate_artifact("admin/model", "launch", "gguf", &artifact, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("full_attention_layers")));
    }

    #[test]
    fn adapter_descriptor_validates_registry_keys_and_modalities() {
        let mut model = verification_test_model(
            "admin/text@adapter",
            DEFAULT_MODEL_CLASS,
            "llama.cpp",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::from([("fixture".to_owned(), "a".repeat(64))]),
                token_prefixes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([(
                        "fixed-text".to_owned(),
                        vec![1; MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS],
                    )]),
                )]),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        model.adapter.tool_call_strategy = "openai_tool_calls".to_owned();
        model.adapter.chat_template_id = "qwen3.5-instruct".to_owned();
        model.adapter.reasoning_passthrough = "preserve".to_owned();
        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut vision_input = model.clone();
        vision_input.caps.vision = true;
        vision_input.adapter.modality_set = vec!["text".to_owned(), "image".to_owned()];
        vision_input
            .adapter
            .endpoint_families
            .push(endpoint_contract_template(mayhem_proto::ENDPOINT_HF_MULTIMODAL_CHAT).unwrap());
        vision_input
            .modality_assessment
            .detected
            .push("image".to_owned());
        vision_input
            .modality_assessment
            .calibrated_fingerprints
            .get_mut("fixture")
            .unwrap()
            .insert("image".to_owned(), "e".repeat(64));
        vision_input
            .modality_assessment
            .resource_profiles
            .entry("fixture".to_owned())
            .or_default()
            .insert(
                "image".to_owned(),
                verification_test_resource_profile("image"),
            );
        vision_input.price_ref_au.rate_map = vec![
            CatalogRateMapEntry {
                unit: "input_token".to_owned(),
                per_unit_au: 1,
                granularity: 1000,
            },
            CatalogRateMapEntry {
                unit: "output_token".to_owned(),
                per_unit_au: 1,
                granularity: 1000,
            },
        ];
        let mut errors = Vec::new();
        validate_model(&vision_input, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut double_billed_vision = vision_input.clone();
        double_billed_vision
            .price_ref_au
            .rate_map
            .push(CatalogRateMapEntry {
                unit: "image".to_owned(),
                per_unit_au: 1,
                granularity: 1,
            });
        let mut errors = Vec::new();
        validate_model(&double_billed_vision, &mut errors);
        assert!(errors.iter().any(
            |error| error.contains("multimodal LLM media input is billed through input_token")
        ));

        let mut invalid = model.clone();
        invalid.adapter.endpoint_families[0].family = "provider_native".to_owned();
        invalid.adapter.chat_template_id = String::new();
        invalid.adapter.tool_call_strategy = "provider_custom".to_owned();
        invalid.adapter.reasoning_passthrough = "leak".to_owned();
        invalid.adapter.modality_set = vec![
            "text".to_owned(),
            "text".to_owned(),
            "image".to_owned(),
            "smell".to_owned(),
        ];
        let mut errors = Vec::new();
        validate_model(&invalid, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("endpoint_families")));
        assert!(errors
            .iter()
            .any(|error| error.contains("chat_template_id")));
        assert!(errors
            .iter()
            .any(|error| error.contains("tool_call_strategy")));
        assert!(errors
            .iter()
            .any(|error| error.contains("reasoning_passthrough")));
        assert!(errors
            .iter()
            .any(|error| error.contains("adapter.modality_set duplicates text")));
        assert!(errors.iter().any(|error| {
            error.contains("adapter.modality_set entry image is not allowed by model caps")
        }));
        assert!(errors
            .iter()
            .any(|error| error.contains("adapter.modality_set entry is unsupported: smell")));
    }

    #[test]
    fn tools_only_text_model_does_not_advertise_legacy_completions() {
        let mut model = verification_test_model(
            "admin/tools-only@fixture",
            DEFAULT_MODEL_CLASS,
            "llama.cpp",
            CanaryRef {
                set_id: "canary-tools-v1".to_owned(),
                match_min: 1.0,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::from([("fixture".to_owned(), "a".repeat(64))]),
                token_prefixes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([(
                        "tools".to_owned(),
                        vec![1; MIN_LAUNCH_CANARY_STABLE_PREFIX_TOKENS],
                    )]),
                )]),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        model.adapter.endpoint_families.retain(|contract| {
            matches!(
                contract.family.as_str(),
                mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS
                    | mayhem_proto::ENDPOINT_OPENAI_RESPONSES
            )
        });
        for contract in &mut model.adapter.endpoint_families {
            contract
                .required_request_attributes
                .push("tools".to_owned());
            contract.required_request_attributes.sort();
            contract.required_request_attributes.dedup();
        }

        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        model
            .adapter
            .endpoint_families
            .retain(|contract| contract.family == mayhem_proto::ENDPOINT_OPENAI_CHAT_COMPLETIONS);
        errors.clear();
        validate_model(&model, &mut errors);
        assert!(errors.iter().any(|error| {
            error.contains("missing required compatible family openai_responses")
        }));
    }

    #[test]
    fn token_canary_video_shape_counts_as_video_input() {
        let model = verification_test_model(
            "admin/video-chat@fixture",
            DEFAULT_MODEL_CLASS,
            "vllm",
            CanaryRef {
                set_id: "canary-video-chat-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let prompt = CanarySetPrompt {
            id: "video".to_owned(),
            messages: vec![serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "describe"},
                    {"type": "video", "video": {"data": "AAAA", "num_frames": 1}}
                ]
            })],
            prompt: None,
            input: None,
            audio_b64: None,
            temperature: Some(0.0),
            decision_temperature: None,
            top_p: None,
            top_k: None,
            min_p: None,
            repeat_penalty: None,
            frequency_penalty: None,
            presence_penalty: None,
            seed: None,
            max_tokens: Some(8),
            endpoint_attributes: BTreeMap::new(),
        };

        assert_eq!(
            canary_prompt_modalities(&model, &prompt),
            BTreeSet::from(["text", "video"])
        );
    }

    #[test]
    fn video_av_canary_counts_generated_av_and_optional_image_conditioning() {
        let model = verification_test_model(
            "admin/video-generation@fixture",
            MODEL_CLASS_VIDEO_GENERATION,
            "sulphur",
            CanaryRef {
                set_id: "canary-video-generation-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_VIDEO_AV_FINGERPRINT.to_owned(),
                verification_tolerance_bps: Some(1_000),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let text_to_video: CanarySetPrompt = serde_json::from_value(serde_json::json!({
            "id": "text-to-video",
            "inputs": "joint audio and video"
        }))
        .expect("parse text-to-video prompt");
        assert_eq!(
            canary_prompt_modalities(&model, &text_to_video),
            BTreeSet::from(["audio", "video"])
        );

        let image_to_video: CanarySetPrompt = serde_json::from_value(serde_json::json!({
            "id": "image-to-video",
            "prompt": "animate this image",
            "request": {
                "input_reference": {
                    "image_url": "data:image/png;base64,AAAA"
                }
            }
        }))
        .expect("parse image-to-video prompt");
        assert_eq!(
            canary_prompt_modalities(&model, &image_to_video),
            BTreeSet::from(["audio", "image", "video"])
        );
    }

    #[test]
    fn decision_canary_counts_structured_state_and_questions_as_text() {
        let model = verification_test_model(
            "admin/decision@fixture",
            MODEL_CLASS_DECISION,
            "laya",
            CanaryRef {
                set_id: "canary-decision-v1".to_owned(),
                match_min: 1.0,
                verification_method: VERIFICATION_DECISION_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let prompt: CanarySetPrompt = serde_json::from_value(serde_json::json!({
            "id": "decision",
            "state": {"message": "Please refund the duplicate charge."},
            "decision_temperature": {"choice": 1.0, "noul": 1.5},
            "questions": {
                "refund_requested": {
                    "type": "noul",
                    "instructions": "Was a refund requested?"
                }
            }
        }))
        .expect("parse decision prompt");

        assert!(prompt.decision_temperature.is_some());

        assert_eq!(
            canary_prompt_modalities(&model, &prompt),
            BTreeSet::from(["text"])
        );
    }

    #[test]
    fn embedding_adapter_and_input_only_pricing_validate() {
        let mut model = verification_test_model(
            "admin/embed@q8",
            "embedding",
            "llama.cpp",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_EMBEDDING_COSINE.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([("fixed-embedding".to_owned(), vec![0.1, 0.2, 0.3])]),
                )]),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        model.price_ref_au.out_per_1k = 0;

        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut wrong_shape = model.clone();
        wrong_shape.adapter.endpoint_families = vec![default_chat_endpoint_contract()];
        let mut errors = Vec::new();
        validate_model(&wrong_shape, &mut errors);
        assert!(errors.iter().any(|error| error.contains(
            "adapter.endpoint_families missing required compatible family openai_embeddings"
        )));
        assert!(errors.iter().any(|error| error.contains(
            "endpoint family openai_chat_completions is not compatible with model_class embedding"
        )));

        let mut text_with_zero_output = verification_test_model(
            "admin/text@zero-output",
            DEFAULT_MODEL_CLASS,
            "llama.cpp",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::from([("fixture".to_owned(), "a".repeat(64))]),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        text_with_zero_output.price_ref_au.out_per_1k = 0;
        let mut errors = Vec::new();
        validate_model(&text_with_zero_output, &mut errors);
        assert!(errors.iter().any(|error| error
            .contains("price_ref_au.out_per_1k must be positive for non-embedding models")));
    }

    #[test]
    fn image_generation_adapter_shape_validates() {
        let mut model = verification_test_model(
            "admin/sd-turbo@small",
            "image-generation",
            "stable-diffusion.cpp",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_SEED_PERCEPTUAL_HASH.to_owned(),
                verification_tolerance_bps: Some(128),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([("fixed-image".to_owned(), "a".repeat(16))]),
                )]),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        model.adapter.tool_call_strategy = "none".to_owned();
        model.adapter.modality_set = vec!["image".to_owned()];
        model.price_ref_au.in_per_1k = 0;
        model.price_ref_au.out_per_1k = 0;
        model.price_ref_au.rate_map = vec![
            CatalogRateMapEntry {
                unit: USAGE_IMAGE.to_owned(),
                per_unit_au: 500,
                granularity: 1,
            },
            CatalogRateMapEntry {
                unit: USAGE_STEP.to_owned(),
                per_unit_au: 2,
                granularity: 1,
            },
        ];

        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut offset_model = model.clone();
        offset_model
            .artifacts
            .get_mut("fixture")
            .unwrap()
            .stable_diffusion_cpp = Some(mayhem_engine::StableDiffusionCppConfig {
            separate_diffusion_model: false,
            guidance_scale_offset: 1,
            steps_offset: -1,
        });
        let mut errors = Vec::new();
        validate_model(&offset_model, &mut errors);
        assert!(errors
            .iter()
            .any(|error| { error.contains("steps range 1..=150 with backend offset -1") }));
        assert!(errors
            .iter()
            .any(|error| { error.contains("cfg_scale range 0..=50 with backend offset 1") }));
        for contract in &mut offset_model.adapter.endpoint_families {
            let (steps, guidance) = match contract.family.as_str() {
                mayhem_proto::ENDPOINT_OPENAI_IMAGE_GENERATIONS => ("steps", "cfg_scale"),
                mayhem_proto::ENDPOINT_HF_TEXT_TO_IMAGE => (
                    "parameters.num_inference_steps",
                    "parameters.guidance_scale",
                ),
                _ => continue,
            };
            contract
                .request_attribute_specs
                .get_mut(steps)
                .unwrap()
                .minimum = Some(2.0);
            contract
                .request_attribute_specs
                .get_mut(guidance)
                .unwrap()
                .maximum = Some(49.0);
        }
        let mut errors = Vec::new();
        validate_model(&offset_model, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut missing_step_price = model.clone();
        missing_step_price
            .price_ref_au
            .rate_map
            .retain(|entry| entry.unit != USAGE_STEP);
        let mut errors = Vec::new();
        validate_model(&missing_step_price, &mut errors);
        assert!(errors
            .iter()
            .any(|error| { error.contains("price_ref_au.rate_map missing required unit step") }));

        let mut wrong_shape = model.clone();
        wrong_shape.adapter.endpoint_families = vec![default_chat_endpoint_contract()];
        let mut errors = Vec::new();
        validate_model(&wrong_shape, &mut errors);
        assert!(errors.iter().any(|error| error.contains(
            "adapter.endpoint_families missing required compatible family openai_image_generations"
        )));
        assert!(errors.iter().any(|error| error.contains(
            "endpoint family openai_chat_completions is not compatible with model_class image-generation"
        )));

        let mut text_with_image_shape = verification_test_model(
            "admin/text@bad-image-shape",
            DEFAULT_MODEL_CLASS,
            "llama.cpp",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::from([("fixture".to_owned(), "a".repeat(64))]),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        text_with_image_shape.adapter.endpoint_families =
            vec![
                endpoint_contract_template(mayhem_proto::ENDPOINT_OPENAI_IMAGE_GENERATIONS)
                    .unwrap(),
            ];
        let mut errors = Vec::new();
        validate_model(&text_with_image_shape, &mut errors);
        assert!(errors.iter().any(|error| error.contains(
            "endpoint family openai_image_generations is not compatible with model_class text-generation"
        )));
    }

    #[test]
    fn comfy_workflow_image_generation_requires_workflow_endpoint_only() {
        let mut model = verification_test_model(
            "admin/comfy-empty@workflow",
            "image-generation",
            "comfyui",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_SEED_PERCEPTUAL_HASH.to_owned(),
                verification_tolerance_bps: Some(128),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([("fixed-image".to_owned(), "a".repeat(16))]),
                )]),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        model.family = "comfy-workflow".to_owned();
        model.adapter.tool_call_strategy = "none".to_owned();
        model.adapter.modality_set = vec!["image".to_owned()];
        model.adapter.endpoint_families =
            vec![
                endpoint_contract_template(mayhem_proto::ENDPOINT_MAYHEM_COMFY_WORKFLOWS).unwrap(),
            ];
        model.workflow = Some(mayhem_proto::ComfyWorkflowCatalogPolicy {
            whitelisted_nodes: vec!["EmptyImage".to_owned(), "SaveImage".to_owned()],
            runtime_id: Some("comfyui-v0.30.1".to_owned()),
            outcome_class: Some("image.light.64".to_owned()),
            max_nodes: Some(8),
            max_width: Some(64),
            max_height: Some(64),
            max_frames: Some(1),
            max_duration_seconds: Some(1),
            max_steps: Some(1),
            max_artifacts: Some(1),
            ..mayhem_proto::ComfyWorkflowCatalogPolicy::default()
        });
        model.price_ref_au.in_per_1k = 0;
        model.price_ref_au.out_per_1k = 0;
        model.price_ref_au.rate_map = vec![
            CatalogRateMapEntry {
                unit: USAGE_IMAGE.to_owned(),
                per_unit_au: 10,
                granularity: 1,
            },
            CatalogRateMapEntry {
                unit: USAGE_STEP.to_owned(),
                per_unit_au: 1,
                granularity: 1,
            },
        ];

        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut missing_workflow_endpoint = model.clone();
        missing_workflow_endpoint.adapter.endpoint_families =
            vec![
                endpoint_contract_template(mayhem_proto::ENDPOINT_OPENAI_IMAGE_GENERATIONS)
                    .unwrap(),
            ];
        let mut errors = Vec::new();
        validate_model(&missing_workflow_endpoint, &mut errors);
        assert!(errors.iter().any(|error| error.contains(
            "adapter.endpoint_families missing required compatible family mayhem_comfy_workflows"
        )));
    }

    #[test]
    fn comfy_workflow_model_class_accepts_governed_pricing_units() {
        let mut model = verification_test_model(
            "admin/comfy-image-class",
            MODEL_CLASS_WORKFLOW,
            "comfyui",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_SEED_PERCEPTUAL_HASH.to_owned(),
                verification_tolerance_bps: Some(128),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([("fixed-image".to_owned(), "a".repeat(16))]),
                )]),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        model.family = "comfy-workflow".to_owned();
        model.workflow = Some(mayhem_proto::ComfyWorkflowCatalogPolicy {
            whitelisted_nodes: vec!["EmptyImage".to_owned(), "SaveImage".to_owned()],
            runtime_id: Some("comfyui-v0.30.1".to_owned()),
            outcome_class: Some("image.light.le1_2mp".to_owned()),
            pricing_unit: Some(USAGE_MEGAPIXEL_STEP.to_owned()),
            max_nodes: Some(8),
            max_width: Some(1024),
            max_height: Some(1024),
            max_steps: Some(40),
            max_artifacts: Some(1),
            ..mayhem_proto::ComfyWorkflowCatalogPolicy::default()
        });
        model.price_ref_au.in_per_1k = 0;
        model.price_ref_au.out_per_1k = 0;
        model.price_ref_au.rate_map = vec![CatalogRateMapEntry {
            unit: USAGE_MEGAPIXEL_STEP.to_owned(),
            per_unit_au: 180_000_000_000_000,
            granularity: 1_000,
        }];

        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        model.price_ref_au.rate_map = vec![CatalogRateMapEntry {
            unit: USAGE_OUTPUT_TOKEN.to_owned(),
            per_unit_au: 1,
            granularity: 1,
        }];
        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(errors.iter().any(|error| error.contains(
            "price_ref_au.rate_map unit output_token is not allowed for model_class workflow"
        )));
    }

    #[test]
    fn non_llm_roster_rate_maps_cover_every_required_machine_unit() {
        let mut model = verification_test_model(
            "admin/non-llm-rate-map-fixture",
            DEFAULT_MODEL_CLASS,
            "fixture",
            CanaryRef {
                set_id: "canary-launch-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_TOKEN_FINGERPRINT.to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        let rate = |unit: &str, per_unit_au, granularity| CatalogRateMapEntry {
            unit: unit.to_owned(),
            per_unit_au,
            granularity,
        };
        let cases = [
            (
                MODEL_CLASS_IMAGE_GENERATION,
                vec![
                    rate(USAGE_IMAGE, 1, 1),
                    rate(USAGE_STEP, 2_499_999_999_999_999, 36),
                ],
            ),
            (
                MODEL_CLASS_STT,
                vec![rate(USAGE_AUDIO_SECOND, 1_000_000_000_000_000, 60)],
            ),
            (
                MODEL_CLASS_TTS,
                vec![
                    rate(USAGE_INPUT_CHARACTER, 1, 1),
                    rate(USAGE_AUDIO_SECOND, 18_000_000_000_000, 1),
                ],
            ),
            (
                MODEL_CLASS_TTS,
                vec![
                    rate(USAGE_INPUT_CHARACTER, 1, 1),
                    rate(USAGE_AUDIO_SECOND, 60_000_000_000_000, 1),
                ],
            ),
            (
                MODEL_CLASS_MUSIC_GENERATION,
                vec![
                    rate(USAGE_INPUT_CHARACTER, 1, 1),
                    rate(USAGE_AUDIO_SECOND, 100_000_000_000_000, 1),
                ],
            ),
            (
                MODEL_CLASS_EMBEDDING,
                vec![rate(USAGE_INPUT_TOKEN, 4_000_000_000_000_000, 1_000_000)],
            ),
            (
                MODEL_CLASS_EMBEDDING,
                vec![rate(USAGE_INPUT_TOKEN, 10_000_000_000_000_000, 1_000_000)],
            ),
        ];

        for (model_class, rate_map) in cases {
            model.model_class = model_class.to_owned();
            model.price_ref_au.rate_map = rate_map;
            let mut errors = Vec::new();
            validate_required_modality_price_units(&model, &mut errors);
            validate_price_rate_map(&model, &mut errors);
            assert!(errors.is_empty(), "{model_class}: {errors:#?}");
        }

        model.model_class = DEFAULT_MODEL_CLASS.to_owned();
        model.price_ref_au.rate_map = vec![
            rate(USAGE_INPUT_TOKEN, 1, 1),
            rate(USAGE_OUTPUT_TOKEN, 1, 1),
            rate(USAGE_AUDIO_SECOND, 1, 1),
        ];
        let mut errors = Vec::new();
        validate_price_rate_map(&model, &mut errors);
        assert!(errors.iter().any(|error| {
            error.contains("unit audio_second is not allowed for model_class text-generation")
        }));
    }

    #[test]
    fn video_generation_requires_video_units_in_every_price_validator() {
        let mut model = verification_test_model(
            "admin/video@small",
            MODEL_CLASS_VIDEO_GENERATION,
            "stable-diffusion.cpp",
            CanaryRef {
                set_id: "canary-video-v1".to_owned(),
                match_min: 0.9,
                verification_method: VERIFICATION_VIDEO_AV_FINGERPRINT.to_owned(),
                verification_tolerance_bps: Some(1_000),
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([("fixed-video".to_owned(), test_video_av_fingerprint())]),
                )]),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        model.price_ref_au.in_per_1k = 0;
        model.price_ref_au.out_per_1k = 0;
        model.price_ref_au.rate_map = vec![
            CatalogRateMapEntry {
                unit: USAGE_VIDEO_SECOND.to_owned(),
                per_unit_au: 500,
                granularity: 1,
            },
            CatalogRateMapEntry {
                unit: USAGE_FRAME.to_owned(),
                per_unit_au: 2,
                granularity: 1,
            },
        ];

        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        model.price_ref_au.rate_map = vec![
            CatalogRateMapEntry {
                unit: USAGE_INPUT_TOKEN.to_owned(),
                per_unit_au: 500,
                granularity: 1,
            },
            CatalogRateMapEntry {
                unit: USAGE_OUTPUT_TOKEN.to_owned(),
                per_unit_au: 2,
                granularity: 1,
            },
        ];
        let mut errors = Vec::new();
        validate_model(&model, &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("missing required unit video_second")));
        assert!(errors
            .iter()
            .any(|error| error.contains("missing required unit frame")));
    }

    #[test]
    fn catalog_modality_resource_profiles_allow_bounded_multi_item_requests() {
        let mut model = verification_test_model(
            "mayhem/workflow@multi-audio",
            MODEL_CLASS_WORKFLOW,
            "comfyui",
            CanaryRef {
                set_id: "canary-workflow-v1".to_owned(),
                match_min: 1.0,
                verification_method: "workflow_admission".to_owned(),
                verification_tolerance_bps: None,
                fingerprints: BTreeMap::new(),
                token_prefixes: BTreeMap::new(),
                perceptual_hashes: BTreeMap::new(),
                embedding_vectors: BTreeMap::new(),
                transcripts: BTreeMap::new(),
                audio_fingerprints: BTreeMap::new(),
                video_fingerprints: BTreeMap::new(),
                decision_fingerprints: BTreeMap::new(),
            },
        );
        model.adapter.modality_set = vec!["audio".to_owned()];
        model.caps.output_modality = Some("audio".to_owned());
        model.caps.output_modalities = vec!["audio".to_owned()];
        model.modality_assessment.detected = vec!["audio".to_owned()];
        let mut profile = verification_test_resource_profile("audio");
        profile.default_max_inflight_items = 2;
        profile.default_max_items_per_request = 2;
        model.modality_assessment.resource_profiles.clear();
        model.modality_assessment.resource_profiles.insert(
            "fixture".to_owned(),
            BTreeMap::from([("audio".to_owned(), profile)]),
        );

        let mut errors = Vec::new();
        validate_modality_resource_profiles(&model, &mut errors);
        assert!(errors.is_empty(), "{errors:#?}");

        let mut bad = model;
        bad.modality_assessment
            .resource_profiles
            .get_mut("fixture")
            .unwrap()
            .get_mut("audio")
            .unwrap()
            .default_max_items_per_request = 3;
        let mut errors = Vec::new();
        validate_modality_resource_profiles(&bad, &mut errors);
        assert!(
            errors
                .iter()
                .any(|error| { error.contains("must use bounded positive request limits") }),
            "{errors:#?}"
        );
    }

    fn verification_test_resource_profile(modality: &str) -> CatalogModalityResourceProfile {
        let measured_working_set_bytes = match modality {
            "image" => 3 * 4,
            "audio" => 48_000 * 4,
            "video" => 224 * 224 * 3 * 4,
            _ => 1,
        }
        .max(10);
        let calibration_baseline_memory_bytes = 1_000_000;
        let calibration_peak_memory_bytes =
            calibration_baseline_memory_bytes + measured_working_set_bytes;
        CatalogModalityResourceProfile {
            unit: match modality {
                "image" => "pixel",
                "audio" => "second",
                "video" => "frame",
                "embedding" => "input_token",
                _ => "",
            }
            .to_owned(),
            measurement_source: "test-fixture".to_owned(),
            max_item_bytes: 1,
            max_item_units: 1,
            measured_item_bytes: 1,
            measured_item_units: 1,
            measured_working_set_bytes,
            calibration_baseline_memory_bytes,
            calibration_peak_memory_bytes,
            calibration_f13_budget_bytes: calibration_peak_memory_bytes + 1_000_000,
            default_max_inflight_items: 1,
            default_max_items_per_request: 1,
        }
    }

    fn verification_test_model(
        model_id: &str,
        model_class: &str,
        engine: &str,
        canary: CanaryRef,
    ) -> CatalogModel {
        let output_modality = match model_class {
            MODEL_CLASS_EMBEDDING => "embedding",
            MODEL_CLASS_IMAGE_GENERATION => "image",
            MODEL_CLASS_VIDEO_GENERATION => "video",
            MODEL_CLASS_TTS | MODEL_CLASS_AUDIO_GENERATION | MODEL_CLASS_MUSIC_GENERATION => {
                "audio"
            }
            MODEL_CLASS_WORKFLOW => "image",
            _ => "text",
        };
        let modality_set = vec![output_modality.to_owned()];
        let mut endpoint_families = required_endpoint_family_names(model_class, &modality_set)
            .into_iter()
            .map(|family| endpoint_contract_template(family).unwrap())
            .collect::<Vec<_>>();
        for contract in &mut endpoint_families {
            match contract.family.as_str() {
                mayhem_proto::ENDPOINT_OPENAI_IMAGE_GENERATIONS => {
                    for (path, value) in [
                        ("n", serde_json::json!(1)),
                        ("width", serde_json::json!(1024)),
                        ("height", serde_json::json!(1024)),
                        ("steps", serde_json::json!(9)),
                        ("cfg_scale", serde_json::json!(0.0)),
                        ("response_format", serde_json::json!("b64_json")),
                    ] {
                        contract
                            .request_attribute_specs
                            .get_mut(path)
                            .unwrap()
                            .default = Some(value);
                    }
                }
                mayhem_proto::ENDPOINT_HF_TEXT_TO_IMAGE => {
                    for (path, value) in [
                        ("parameters.width", serde_json::json!(1024)),
                        ("parameters.height", serde_json::json!(1024)),
                        ("parameters.num_inference_steps", serde_json::json!(9)),
                        ("parameters.guidance_scale", serde_json::json!(0.0)),
                    ] {
                        contract
                            .request_attribute_specs
                            .get_mut(path)
                            .unwrap()
                            .default = Some(value);
                    }
                }
                _ => {}
            }
        }
        CatalogModel {
            model_id: model_id.to_owned(),
            model_class: model_class.to_owned(),
            family: "fixture".to_owned(),
            params_b: 1.0,
            tier: "launch".to_owned(),
            min_app_version: None,
            provenance: Provenance {
                source: SourceRef {
                    kind: "huggingface".to_owned(),
                    repo: "admin/source".to_owned(),
                    revision: "1".repeat(40),
                    publisher_key: None,
                },
                conversion: vec![ConversionRef {
                    tool: "fixture-convert".to_owned(),
                    method: "fixture".to_owned(),
                    input_sha256: "2".repeat(64),
                    output_sha256: "3".repeat(64),
                }],
                license: "apache-2.0".to_owned(),
                license_sha256: "4".repeat(64),
            },
            artifacts: BTreeMap::from([(
                "fixture".to_owned(),
                CatalogArtifact {
                    engine: engine.to_owned(),
                    openai_compatible: None,
                    stable_diffusion_cpp: (engine == "stable-diffusion.cpp")
                        .then_some(mayhem_engine::StableDiffusionCppConfig::default()),
                    mlx_runtime: mayhem_engine::MlxRuntimeConfig::default(),
                    kv_cache: None,
                    speciality_levels: None,
                    source: SourceRef {
                        kind: "huggingface".to_owned(),
                        repo: "admin/model".to_owned(),
                        revision: "5".repeat(40),
                        publisher_key: None,
                    },
                    upstream_source: None,
                    path: "model.safetensors".to_owned(),
                    artifact_root: "6".repeat(64),
                    artifact_root_kind: "blake3_merkle_v1".to_owned(),
                    weights_bytes: 1,
                    source_sha256: Some("7".repeat(64)),
                    tokenizer_sha256: None,
                    chat_template_sha256: None,
                    min_compute_cap: None,
                    download_check: false,
                    notes: None,
                    sidecars: BTreeMap::new(),
                },
            )]),
            caps: CatalogCaps {
                tools: model_class == DEFAULT_MODEL_CLASS,
                json: model_class == DEFAULT_MODEL_CLASS,
                ctx_max: 1024,
                vision: false,
                image: matches!(
                    model_class,
                    MODEL_CLASS_IMAGE_GENERATION | MODEL_CLASS_WORKFLOW
                ),
                video: model_class == MODEL_CLASS_VIDEO_GENERATION,
                audio: matches!(
                    model_class,
                    MODEL_CLASS_TTS | MODEL_CLASS_AUDIO_GENERATION | MODEL_CLASS_MUSIC_GENERATION
                ),
                output_modality: Some(output_modality.to_owned()),
                output_modalities: vec![output_modality.to_owned()],
            },
            requirements: CatalogRequirements {
                min_ram_gb: 1,
                min_vram_gb_full_offload: 0,
                cpu_flags: Vec::new(),
                backends: vec![engine.to_owned()],
            },
            adapter: CatalogAdapter {
                endpoint_families,
                modality_set,
                tool_call_strategy: if model_class == DEFAULT_MODEL_CLASS {
                    "mayhem_json".to_owned()
                } else {
                    "none".to_owned()
                },
                ..CatalogAdapter::default()
            },
            modality_assessment: CatalogModalityAssessment {
                detected: vec![output_modality.to_owned()],
                evidence: vec!["test fixture".to_owned()],
                calibrated_fingerprints: BTreeMap::from([(
                    "fixture".to_owned(),
                    BTreeMap::from([(output_modality.to_owned(), "f".repeat(64))]),
                )]),
                resource_profiles: if output_modality == "text" {
                    BTreeMap::new()
                } else {
                    BTreeMap::from([(
                        "fixture".to_owned(),
                        BTreeMap::from([(
                            output_modality.to_owned(),
                            verification_test_resource_profile(output_modality),
                        )]),
                    )])
                },
            },
            speciality_assessment: CatalogSpecialityAssessment {
                evidence: vec!["test fixture researched: no model specialities".to_owned()],
                ..CatalogSpecialityAssessment::default()
            },
            sampling: CatalogSamplingProfile::default(),
            workflow: None,
            workflow_media: None,
            canary,
            price_ref_au: PriceRef {
                denom: "au_usd".to_owned(),
                in_per_1k: 1,
                out_per_1k: 1,
                per_req_au: 0,
                min_session_au: 0,
                rate_map: Vec::new(),
            },
        }
    }

    #[test]
    fn openai_compatible_kv_metadata_and_video_input_validate() {
        let draft_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../catalog/drafts/qwen3.8-flash-next-nvfp4/artifact-binding.values.json");
        let draft: Value = serde_json::from_slice(
            &fs::read(&draft_path)
                .unwrap_or_else(|error| panic!("reading {}: {error}", draft_path.display())),
        )
        .expect("artifact binding draft JSON");
        let artifact: CatalogArtifact = serde_json::from_value(draft["artifact"].clone())
            .expect("OpenAI-compatible artifact binding");

        let mut artifact_errors = Vec::new();
        validate_artifact(
            "Qwen/Qwen3.8-Flash-Next",
            "launch",
            "nvfp4",
            &artifact,
            &mut artifact_errors,
        );
        assert!(artifact_errors.is_empty(), "{artifact_errors:#?}");

        let mut drifted = artifact.clone();
        drifted
            .openai_compatible
            .as_mut()
            .unwrap()
            .server_info_checks
            .insert(
                "/kv_cache_dtype".to_owned(),
                Value::String("bfloat16".to_owned()),
            );
        artifact_errors.clear();
        validate_artifact(
            "Qwen/Qwen3.8-Flash-Next",
            "launch",
            "nvfp4",
            &drifted,
            &mut artifact_errors,
        );
        assert!(artifact_errors.iter().any(|error| error.contains(
            "KV-cache dtype fp8_e4m3 must match the signed /server_info /kv_cache_dtype check"
        )));

        let catalog = repository_catalog();
        let mut model = catalog
            .models
            .iter()
            .find(|model| model.model_id == "Qwen/Qwen3.8-27B")
            .expect("Qwen3.8 multimodal fixture")
            .clone();
        model.model_id = "Qwen/Qwen3.8-Flash-Next".to_owned();
        model.caps.video = false;
        assert!(model_has_input_modality(&model, "video"));
        model.artifacts = BTreeMap::from([("nvfp4".to_owned(), artifact)]);
        let mut model_errors = Vec::new();
        validate_model(&model, &mut model_errors);
        assert!(
            !model_errors.iter().any(|error| {
                error.contains("openai_compatible capability video must match model caps")
                    || error.contains("caps.video output")
                    || error.contains("declares a KV-cache profile for unsupported engine")
            }),
            "{model_errors:#?}"
        );

        model
            .adapter
            .modality_set
            .retain(|modality| modality != "video");
        model_errors.clear();
        validate_model(&model, &mut model_errors);
        assert!(model_errors.iter().any(|error| {
            error.contains("openai_compatible capability video must match model caps")
        }));
    }

    #[test]
    fn qwen4_gb10_requires_its_exact_vllm_cache_evidence_binding() {
        let draft: Value = serde_json::from_str(include_str!(
            "../../../catalog/drafts/qwen3.8-flash-next-nvfp4/artifact-binding.values.json"
        ))
        .unwrap();
        let mut artifact: CatalogArtifact =
            serde_json::from_value(draft["artifact"].clone()).unwrap();
        let runtime = artifact.openai_compatible.as_mut().unwrap();
        runtime.runtime_id = QWEN4_GB10_RUNTIME_ID.to_owned();
        runtime.runtime_revision = QWEN4_GB10_RUNTIME_REVISION.to_owned();
        runtime.implementation = "vllm".to_owned();
        runtime.implementation_version = QWEN4_GB10_RUNTIME_BUILD.to_owned();
        runtime.container_image_digest = QWEN4_GB10_IMAGE_DIGEST.to_owned();
        runtime.served_model = QWEN4_GB10_MODEL_ID.to_owned();
        runtime.max_concurrent = 1;
        runtime.runtime_recipe_sha256 = crate::managed_openai_compatible::QWEN4_GB10_RECIPE_SHA256.to_owned();
        runtime.server_info_checks.insert(
            "/version".to_owned(),
            Value::String(QWEN4_GB10_RUNTIME_BUILD.to_owned()),
        );
        runtime
            .server_info_checks
            .insert("/kv_cache_dtype".to_owned(), Value::String("fp8".to_owned()));
        artifact.kv_cache.as_mut().unwrap().dtype = "fp8".to_owned();

        let qwen4_policy_rejects = |model_id, artifact: &CatalogArtifact| {
            let mut errors = Vec::new();
            validate_artifact(model_id, "launch", "nvfp4", artifact, &mut errors);
            errors.iter().any(|error| error.contains("Qwen4 GB10 requires"))
        };
        assert!(!qwen4_policy_rejects(QWEN4_GB10_MODEL_ID, &artifact));
        assert!(qwen4_policy_rejects("different/model", &artifact));

        let mut mismatched = artifact.clone();
        mismatched
            .openai_compatible
            .as_mut()
            .unwrap()
            .server_info_checks
            .remove("/kv_cache_dtype");
        assert!(qwen4_policy_rejects(QWEN4_GB10_MODEL_ID, &mismatched));

        let mut stale = artifact.clone();
        stale.openai_compatible.as_mut().unwrap().max_concurrent = 2;
        assert!(qwen4_policy_rejects(QWEN4_GB10_MODEL_ID, &stale));
        let runtime = stale.openai_compatible.as_mut().unwrap();
        runtime.max_concurrent = 1;
        runtime.runtime_recipe_sha256 = "a".repeat(64);
        assert!(qwen4_policy_rejects(QWEN4_GB10_MODEL_ID, &stale));

        let mut mismatched = artifact.clone();
        mismatched
            .openai_compatible
            .as_mut()
            .unwrap()
            .container_image_digest = format!("sha256:{}", "a".repeat(64));
        assert!(qwen4_policy_rejects(QWEN4_GB10_MODEL_ID, &mismatched));
    }

    #[test]
    fn managed_dispatch_capacity_must_match_the_selected_runtime() {
        let (mut catalog, root, name) = catalog_with_managed_mode();
        let model = catalog.models.iter().find(|m| m.artifacts.values().any(|a| a.artifact_root == root)).unwrap().clone();
        let mode = catalog.managed_execution_modes.get_mut(&root).unwrap().get_mut("arm").unwrap();
        let capacity = mode.profile.managed().unwrap().runtime.max_concurrent;
        assert_eq!(capacity, 1);
        assert!(execution_mode_model(&model, &name, mode).is_ok());
        mode.generation_execution_profile.as_mut().unwrap().max_concurrent = Some(2);
        let err = execution_mode_model(&model, &name, mode).unwrap_err();
        assert!(err.to_string().contains("must equal the managed runtime capacity"));
    }

    fn hex_string(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }
}
