use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
#[cfg(test)]
use mayhem_proto::DEEPSEEK_V41_NATIVE_MODEL_ID as DEEPSEEK_V41_MODEL_ID;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

mod deepseek_usage;
mod infernix_tool_text;

use crate::{
    verify_artifact, CancellationToken, ConcurrentGenerationBackend, EngineBackend, EngineError,
    FinishReason, GenerateOutput, GenerateRequest, GenerateSpecialityTarget, GrammarSpec,
    LoadConfig, LoadedModelInfo, Result, TokenChunk, TokenSink, Tokenization, ToolSpec,
    UsageCounters,
};

mod gguf_snapshot;
mod infernix_snapshot;

fn verify_runtime_snapshot(
    runtime: &OpenAiCompatibleRuntimeBinding,
    artifact: &crate::ModelArtifact,
) -> Result<()> {
    match runtime.implementation.as_str() {
        "infernix" => infernix_snapshot::verify(runtime, artifact),
        "llama.cpp" => gguf_snapshot::verify(runtime, artifact),
        _ => verify_artifact(artifact),
    }
}

const BACKEND_ID: &str = "openai-compatible";
const REQUEST_POLL_INTERVAL: Duration = Duration::from_millis(10);
const IDENTITY_PROBE_INTERVAL: Duration = Duration::from_secs(10);
const IDENTITY_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const IDENTITY_UNAVAILABLE_GRACE: Duration = Duration::from_secs(30);
const IDENTITY_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_SHAPE_DIAGNOSTIC_LIMIT: u64 = 64;
static OUTPUT_SHAPE_DIAGNOSTIC_EMITTED: AtomicU64 = AtomicU64::new(0);

fn output_shape_diagnostics_enabled() -> bool {
    std::env::var_os("MAYHEM_PROVIDER_OUTPUT_DIAGNOSTICS").as_deref() == Some(OsStr::new("1"))
        || std::env::var_os("MAYHEM_PROVIDER_OUTPUT_DIAGNOSTICS_FILE")
            .is_some_and(|path| Path::new(&path).is_file())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct NativeResponseShape {
    finish_reason: &'static str,
    content_bytes: usize,
    reasoning_bytes: usize,
    tool_calls: usize,
    // SSE arguments are fragments. Validate only the complete string after
    // joining the native fragments for each tool-call index.
    fragment_bytes_match: bool,
    native_arguments_valid_json: bool,
    envelope_arguments_valid_json: bool,
}

impl NativeResponseShape {
    fn anomalous(self) -> bool {
        !self.native_arguments_valid_json
            || !self.envelope_arguments_valid_json
            || (self.content_bytes == 0 && self.tool_calls == 0)
    }
}

fn log_native_response_shape(shape: NativeResponseShape) {
    if !shape.anomalous() || !output_shape_diagnostics_enabled() {
        return;
    }
    if OUTPUT_SHAPE_DIAGNOSTIC_EMITTED
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count < OUTPUT_SHAPE_DIAGNOSTIC_LIMIT).then_some(count + 1)
        })
        .is_err()
    {
        return;
    }
    eprintln!(
        "[provider-output-shape] finish_reason={} content_bytes={} reasoning_bytes={} tool_calls={} fragment_bytes_match={} native_arguments_valid_json={} envelope_arguments_valid_json={}",
        shape.finish_reason,
        shape.content_bytes,
        shape.reasoning_bytes,
        shape.tool_calls,
        shape.fragment_bytes_match,
        shape.native_arguments_valid_json,
        shape.envelope_arguments_valid_json,
    );
}
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(45);
const DEEPSEEK_RUNTIME_ID: &str = "llama-cpp-deepseek-v41-rtx";
const DEEPSEEK_RUNTIME_REVISION: &str = "f7c9e791ea1695e3c3ae5912e387d707d37284d3";
const ALLOWED_CAPABILITIES: &[&str] = &[
    "cancellation",
    "image",
    "json",
    "prefix_cache",
    "reasoning",
    "streaming",
    "tools",
    "video",
];

/// Runtime and serving identity committed by the signed catalog artifact.
/// The operator supplies the loopback origin separately; network topology is
/// deliberately not catalog data.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenAiCompatibleRuntimeBinding {
    pub schema_version: u32,
    pub lifecycle: OpenAiCompatibleLifecycle,
    pub runtime_id: String,
    pub runtime_version: String,
    pub runtime_revision: String,
    pub implementation: String,
    pub implementation_version: String,
    pub container_image_digest: String,
    pub served_model: String,
    pub native_context: u32,
    pub served_context: u32,
    pub max_concurrent: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibrated_peak_gpu_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibrated_peak_host_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_measurement_source: Option<String>,
    pub model_snapshot_file_count: u32,
    pub snapshot_manifest_sidecar: String,
    pub snapshot_manifest_sha256: String,
    pub runtime_recipe_sidecar: String,
    pub runtime_recipe_sha256: String,
    pub capabilities: BTreeSet<String>,
    pub server_info_checks: BTreeMap<String, Value>,
    pub preflight: OpenAiCompatiblePreflightProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_cache_metric: Option<String>,
}

/// Signed request controls and budgets used to prove live capabilities.  These
/// are catalog data because a model's default reasoning mode can consume a
/// short probe before it emits text, JSON, or a tool call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenAiCompatiblePreflightProfile {
    pub non_reasoning_chat_template_kwargs: BTreeMap<String, Value>,
    pub reasoning_chat_template_kwargs: BTreeMap<String, Value>,
    pub streaming_max_tokens: u32,
    pub tools_max_tokens: u32,
    pub json_max_tokens: u32,
    pub reasoning_max_tokens: u32,
    pub cache_max_tokens: u32,
    pub cancellation_max_tokens: u32,
    pub concurrency_max_tokens: u32,
    pub cancellation_idle_metrics: BTreeSet<String>,
    pub concurrency_active_metric: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiCompatibleLifecycle {
    ManagedOrVerifiedAttach,
}

impl OpenAiCompatibleRuntimeBinding {
    pub fn allows_verified_attach(&self) -> bool {
        // The vLLM version endpoint attests a build string only. For this
        // engine Core must also own the container launched from the signed recipe.
        self.lifecycle == OpenAiCompatibleLifecycle::ManagedOrVerifiedAttach
            && !matches!(self.implementation.as_str(), "vllm" | "llama.cpp" | "infernix")
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 1 {
            return Err(invalid("runtime binding schema_version must be 1"));
        }
        for (name, value) in [
            ("runtime_id", self.runtime_id.as_str()),
            ("runtime_version", self.runtime_version.as_str()),
            ("implementation", self.implementation.as_str()),
            (
                "implementation_version",
                self.implementation_version.as_str(),
            ),
        ] {
            if !safe_identity(value) {
                return Err(invalid(format!(
                    "runtime binding {name} must be a safe non-empty identifier"
                )));
            }
        }
        if !matches!(self.runtime_revision.len(), 40 | 64)
            || !self
                .runtime_revision
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || self.runtime_revision != self.runtime_revision.to_ascii_lowercase()
        {
            return Err(invalid(
                "runtime binding runtime_revision must be exact lowercase 20- or 32-byte hex",
            ));
        }
        let Some(container_digest) = self.container_image_digest.strip_prefix("sha256:") else {
            return Err(invalid(
                "runtime binding container_image_digest must use sha256:<lowercase-hex>",
            ));
        };
        if container_digest.len() != 64
            || !container_digest
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || container_digest != container_digest.to_ascii_lowercase()
        {
            return Err(invalid(
                "runtime binding container_image_digest must be exact lowercase SHA-256",
            ));
        }
        if self.served_model.trim().is_empty()
            || self.served_model.len() > 256
            || self.served_model.chars().any(char::is_control)
        {
            return Err(invalid(
                "runtime binding served_model must be a non-empty printable value of at most 256 bytes",
            ));
        }
        if self.implementation == "vllm"
            && self
                .server_info_checks
                .get("/version")
                .and_then(Value::as_str)
                != Some(self.implementation_version.as_str())
        {
            return Err(invalid("vLLM requires a signed build version check"));
        }
        if self.implementation == "llama.cpp" {
            let checks = &self.server_info_checks;
            if checks.get("/build_info").and_then(Value::as_str)
                != Some(self.implementation_version.as_str())
                || checks.get("/total_slots").and_then(Value::as_u64)
                    != Some(u64::from(self.max_concurrent))
                || checks
                    .get("/default_generation_settings/n_ctx")
                    .and_then(Value::as_u64)
                    != Some(u64::from(self.served_context))
            {
                return Err(invalid(
                    "llama.cpp requires signed build, slot count and per-slot context checks",
                ));
            }
        }
        if self.implementation == "infernix" {
            let checks = &self.server_info_checks;
            let context = u64::from(self.served_context);
            let slots = u64::from(self.max_concurrent);
            if checks.get("/version").and_then(Value::as_str) != Some(self.implementation_version.as_str())
                || checks.get("/model").and_then(Value::as_str) != Some(self.served_model.as_str())
                || checks.get("/context").and_then(Value::as_u64) != Some(context)
                || checks.get("/slots").and_then(Value::as_u64) != Some(slots)
                || checks.get("/kv_tokens").and_then(Value::as_u64) != Some(slots * context)
                || checks.get("/prefix_cache") != Some(&Value::Bool(true))
                || !self.capabilities.contains("prefix_cache")
            {
                return Err(invalid("Infernix requires signed build, model, full context per slot and prefix cache checks"));
            }
        }
        if matches!(self.implementation.as_str(), "vllm" | "llama.cpp" | "infernix") {
            if self.served_context == 0 || self.served_context > self.native_context {
                return Err(invalid(
                    "served context must be positive and within the checkpoint native context",
                ));
            }
        } else if self.native_context == 0 || self.served_context < self.native_context {
            return Err(invalid("runtime binding contexts must be positive and served_context must cover native_context"));
        }
        if !(1..=64).contains(&self.max_concurrent) {
            return Err(invalid(
                "runtime binding max_concurrent must be between 1 and 64",
            ));
        }
        match (
            self.calibrated_peak_gpu_memory_bytes,
            self.calibrated_peak_host_memory_bytes,
            self.memory_measurement_source.as_deref(),
        ) {
            (None, None, None) => {}
            (Some(gpu), Some(host), Some(source))
                if gpu > 0 && host > 0 && !source.trim().is_empty() && source.len() <= 1024 => {}
            _ => {
                return Err(invalid(
                    "runtime binding calibrated GPU/host peak bytes and memory measurement source must be supplied together",
                ));
            }
        }
        if self.model_snapshot_file_count == 0 {
            return Err(invalid(
                "runtime binding model_snapshot_file_count must be positive",
            ));
        }
        for (label, sidecar) in [
            (
                "snapshot_manifest_sidecar",
                self.snapshot_manifest_sidecar.as_str(),
            ),
            (
                "runtime_recipe_sidecar",
                self.runtime_recipe_sidecar.as_str(),
            ),
        ] {
            if !safe_identity(sidecar) {
                return Err(invalid(format!(
                    "runtime binding {label} must be a safe sidecar name"
                )));
            }
        }
        if self.snapshot_manifest_sidecar == self.runtime_recipe_sidecar {
            return Err(invalid(
                "runtime binding snapshot and recipe sidecars must be distinct",
            ));
        }
        for (label, digest) in [
            (
                "snapshot_manifest_sha256",
                self.snapshot_manifest_sha256.as_str(),
            ),
            ("runtime_recipe_sha256", self.runtime_recipe_sha256.as_str()),
        ] {
            if digest.len() != 64
                || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                || digest != digest.to_ascii_lowercase()
            {
                return Err(invalid(format!(
                    "runtime binding {label} must be exact lowercase SHA-256"
                )));
            }
        }
        if !self.capabilities.contains("streaming") {
            return Err(invalid(
                "runtime binding capabilities must include streaming",
            ));
        }
        for capability in &self.capabilities {
            if !ALLOWED_CAPABILITIES.contains(&capability.as_str()) {
                return Err(invalid(format!(
                    "runtime binding contains unsupported capability {capability}"
                )));
            }
        }
        if self.server_info_checks.is_empty() || self.server_info_checks.len() > 32 {
            return Err(invalid(
                "runtime binding server_info_checks must contain 1 to 32 exact checks",
            ));
        }
        for (pointer, expected) in &self.server_info_checks {
            if !pointer.starts_with('/')
                || pointer.len() > 256
                || matches!(expected, Value::Array(_) | Value::Object(_))
            {
                return Err(invalid(format!(
                    "runtime binding server_info check {pointer:?} must be a JSON pointer to a scalar"
                )));
            }
        }
        self.preflight
            .validate(self.capabilities.contains("cancellation"))?;
        if self.capabilities.contains("prefix_cache") && self.implementation != "llama.cpp" {
            let metric = self
                .prefix_cache_metric
                .as_deref()
                .ok_or_else(|| invalid("prefix_cache capability requires prefix_cache_metric"))?;
            if !safe_metric_name(metric) {
                return Err(invalid(
                    "runtime binding prefix_cache_metric must be a safe Prometheus metric name",
                ));
            }
        } else if self.prefix_cache_metric.is_some() {
            return Err(invalid(
                "runtime binding prefix_cache_metric requires a metrics-based prefix cache proof",
            ));
        }
        Ok(())
    }
}

impl OpenAiCompatiblePreflightProfile {
    fn validate(&self, cancellation_claimed: bool) -> Result<()> {
        for (label, controls) in [
            (
                "non_reasoning_chat_template_kwargs",
                &self.non_reasoning_chat_template_kwargs,
            ),
            (
                "reasoning_chat_template_kwargs",
                &self.reasoning_chat_template_kwargs,
            ),
        ] {
            if controls.len() > 16 {
                return Err(invalid(format!("preflight {label} has too many controls")));
            }
            for (key, value) in controls {
                if !safe_identity(key) || matches!(value, Value::Array(_) | Value::Object(_)) {
                    return Err(invalid(format!(
                        "preflight {label}.{key} must be a scalar chat-template control"
                    )));
                }
            }
        }
        for (label, budget) in [
            ("streaming_max_tokens", self.streaming_max_tokens),
            ("tools_max_tokens", self.tools_max_tokens),
            ("json_max_tokens", self.json_max_tokens),
            ("reasoning_max_tokens", self.reasoning_max_tokens),
            ("cache_max_tokens", self.cache_max_tokens),
            ("cancellation_max_tokens", self.cancellation_max_tokens),
            ("concurrency_max_tokens", self.concurrency_max_tokens),
        ] {
            if !(1..=16_384).contains(&budget) {
                return Err(invalid(format!(
                    "preflight {label} must be between 1 and 16384"
                )));
            }
        }
        if cancellation_claimed && self.cancellation_idle_metrics.is_empty() {
            return Err(invalid(
                "cancellation capability requires signed cancellation_idle_metrics",
            ));
        }
        for metric in &self.cancellation_idle_metrics {
            if !safe_metric_name(metric) {
                return Err(invalid(format!(
                    "preflight cancellation idle metric {metric:?} is invalid"
                )));
            }
        }
        if !safe_metric_name(&self.concurrency_active_metric) {
            return Err(invalid(
                "preflight concurrency_active_metric must be a safe Prometheus metric name",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct OpenAiCompatibleBackendConfig {
    pub base_url: String,
    pub runtime: OpenAiCompatibleRuntimeBinding,
    pub readiness_timeout: Duration,
}

#[derive(Debug)]
struct GenerationGate {
    capacity: usize,
    active: Mutex<usize>,
    changed: Condvar,
}

impl GenerationGate {
    fn is_active(&self) -> bool {
        self.active.lock().is_ok_and(|active| *active > 0)
    }

    fn acquire(self: &Arc<Self>, cancellation: &CancellationToken) -> Result<GenerationPermit> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| backend_error("generation gate lock poisoned"))?;
        loop {
            cancellation.check()?;
            if *active < self.capacity {
                *active += 1;
                return Ok(GenerationPermit {
                    gate: Arc::clone(self),
                });
            }
            let (next, _) = self
                .changed
                .wait_timeout(active, Duration::from_millis(25))
                .map_err(|_| backend_error("generation gate lock poisoned"))?;
            active = next;
        }
    }
}

struct GenerationPermit {
    gate: Arc<GenerationGate>,
}

impl Drop for GenerationPermit {
    fn drop(&mut self) {
        if let Ok(mut active) = self.gate.active.lock() {
            *active = active.saturating_sub(1);
            self.gate.changed.notify_one();
        }
    }
}

#[derive(Clone)]
struct LoadedBackend {
    client: Client,
    base_url: Url,
    runtime: OpenAiCompatibleRuntimeBinding,
    artifact: crate::ModelArtifact,
    ctx_size: u32,
    proven_capabilities: BTreeSet<String>,
    gate: Arc<GenerationGate>,
}

pub struct OpenAiCompatibleBackend {
    config: OpenAiCompatibleBackendConfig,
    loaded: Option<Arc<LoadedBackend>>,
    identity_health: IdentityHealth,
}

#[derive(Default)]
struct IdentityHealth {
    next_probe_at: Option<Instant>,
    first_unavailable_at: Option<Instant>,
    failed: bool,
    probe: Option<mpsc::Receiver<IdentityProbeOutcome>>,
}

struct IdentityProbeOutcome {
    result: std::result::Result<(), IdentityProbeError>,
    generation_active: bool,
}

enum IdentityProbeError {
    Unavailable {
        endpoint: &'static str,
        reason: String,
    },
    Mismatch {
        endpoint: &'static str,
        reason: String,
    },
}

impl IdentityProbeError {
    fn into_engine_error(self) -> EngineError {
        match self {
            Self::Unavailable { endpoint, reason } | Self::Mismatch { endpoint, reason } => {
                backend_error(format!("/{endpoint} identity check: {reason}"))
            }
        }
    }
}

impl OpenAiCompatibleBackend {
    pub fn new(config: OpenAiCompatibleBackendConfig) -> Result<Self> {
        config.runtime.validate()?;
        validate_loopback_base_url(&config.base_url)?;
        Ok(Self {
            config,
            loaded: None,
            identity_health: IdentityHealth::default(),
        })
    }

    fn loaded(&self) -> Result<Arc<LoadedBackend>> {
        self.loaded.clone().ok_or(EngineError::NotLoaded)
    }
}

impl EngineBackend for OpenAiCompatibleBackend {
    fn backend_id(&self) -> &'static str {
        BACKEND_ID
    }

    fn load(&mut self, config: LoadConfig) -> Result<LoadedModelInfo> {
        self.config.runtime.validate()?;
        let limit = self
            .config
            .runtime
            .native_context
            .min(self.config.runtime.served_context);
        if config.ctx_size == 0 || config.ctx_size > limit {
            return Err(invalid(format!(
                "requested ctx_size {} exceeds signed context limit {}",
                config.ctx_size, limit
            )));
        }
        verify_runtime_snapshot(&self.config.runtime, &config.artifact)?;
        let base_url = validate_loopback_base_url(&self.config.base_url)?;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(map_http_error)?;
        let loaded = Arc::new(LoadedBackend {
            client,
            base_url,
            runtime: self.config.runtime.clone(),
            artifact: config.artifact.clone(),
            ctx_size: config.ctx_size,
            proven_capabilities: BTreeSet::new(),
            gate: Arc::new(GenerationGate {
                capacity: usize::try_from(self.config.runtime.max_concurrent)
                    .map_err(|_| invalid("max_concurrent does not fit usize"))?,
                active: Mutex::new(0),
                changed: Condvar::new(),
            }),
        });
        let deadline = std::time::Instant::now() + self.config.readiness_timeout;
        loop {
            match verify_live_identity(&loaded).map_err(IdentityProbeError::into_engine_error) {
                Ok(()) => break,
                Err(error) if std::time::Instant::now() < deadline => {
                    thread::sleep(Duration::from_secs(2));
                    if std::time::Instant::now() >= deadline {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        if loaded.runtime.implementation == "vllm" {
            if let Some(expected) = loaded.runtime.server_info_checks.get("/kv_cache_dtype") {
                let metrics = read_identity_metrics(&loaded)?;
                let dtype = vllm_cache_dtype(&metrics)?;
                if Some(dtype.as_str()) != expected.as_str() {
                    return Err(invalid(
                        "initialized vLLM KV cache differs from signed dtype",
                    ));
                }
            }
        }
        let proven_capabilities = preflight_capabilities(&loaded)?;
        let mut admitted = Arc::unwrap_or_clone(loaded);
        admitted.proven_capabilities = proven_capabilities;
        let admitted = Arc::new(admitted);
        self.loaded = Some(Arc::clone(&admitted));
        self.identity_health = IdentityHealth::default();
        Ok(LoadedModelInfo {
            backend: BACKEND_ID.to_owned(),
            artifact: config.artifact,
            ctx_size: config.ctx_size,
            n_ctx_train: self.config.runtime.native_context,
            n_vocab: 0,
        })
    }

    fn prefix_caching_enabled(&self) -> bool {
        self.loaded
            .as_ref()
            .is_some_and(|loaded| loaded.proven_capabilities.contains("prefix_cache"))
    }

    fn loaded_backend_evidence(&self) -> Option<Value> {
        let loaded = self.loaded.as_ref()?;
        Some(json!({
            "schema_version": 1,
            "engine": BACKEND_ID,
            "lifecycle": loaded.runtime.lifecycle,
            "runtime_id": loaded.runtime.runtime_id,
            "runtime_version": loaded.runtime.runtime_version,
            "runtime_revision": loaded.runtime.runtime_revision,
            "implementation": loaded.runtime.implementation,
            "implementation_version": loaded.runtime.implementation_version,
            "container_image_digest": loaded.runtime.container_image_digest,
            "snapshot_manifest_sha256": loaded.runtime.snapshot_manifest_sha256,
            "runtime_recipe_sha256": loaded.runtime.runtime_recipe_sha256,
            "served_model": loaded.runtime.served_model,
            "native_context": loaded.runtime.native_context,
            "served_context": loaded.runtime.served_context,
            "max_concurrent": loaded.runtime.max_concurrent,
            "ctx_size": loaded.ctx_size,
            "artifact_format": loaded.artifact.format,
            "proven_capabilities": loaded.proven_capabilities,
        }))
    }

    fn component_healthy(&mut self) -> bool {
        let Some(loaded) = self.loaded.as_ref() else {
            return false;
        };
        // Only one bounded probe is in flight. Health I/O must not block the
        // provider's request, cancellation, and receipt dispatch loop.
        let outcome = if let Some(probe) = self.identity_health.probe.as_ref() {
            match probe.try_recv() {
                Ok(outcome) => outcome,
                Err(mpsc::TryRecvError::Empty) => return !self.identity_health.failed,
                Err(mpsc::TryRecvError::Disconnected) => IdentityProbeOutcome {
                    result: Err(IdentityProbeError::Unavailable {
                        endpoint: "identity",
                        reason: "identity probe worker stopped".to_owned(),
                    }),
                    generation_active: false,
                },
            }
        } else {
            if self
                .identity_health
                .next_probe_at
                .is_some_and(|at| Instant::now() < at)
            {
                return !self.identity_health.failed;
            }
            let loaded = Arc::clone(loaded);
            let (tx, rx) = mpsc::sync_channel(1);
            self.identity_health.probe = Some(rx);
            thread::spawn(move || {
                let active_before = loaded.gate.is_active();
                let result = verify_live_identity(&loaded);
                let generation_active = active_before || loaded.gate.is_active();
                let _ = tx.send(IdentityProbeOutcome {
                    result,
                    generation_active,
                });
            });
            return !self.identity_health.failed;
        };
        self.identity_health.probe = None;
        match outcome.result {
            Ok(()) => {
                if self.identity_health.first_unavailable_at.take().is_some() {
                    eprintln!("[provider-identity] runtime identity probe recovered");
                }
                self.identity_health.failed = false;
                self.identity_health.next_probe_at = Some(Instant::now() + IDENTITY_PROBE_INTERVAL);
            }
            Err(IdentityProbeError::Unavailable {
                endpoint: "server_info",
                ..
            }) if outcome.generation_active && !self.identity_health.failed => {
                // /v1/models was verified before /server_info. Some servers
                // obtain runtime details through the inference scheduler, so
                // prefill can delay that response without losing the runtime.
                // Keep probing: explicit identity mismatches still retire it,
                // and unavailable idle runtimes still have the normal grace.
                self.identity_health.first_unavailable_at = None;
                self.identity_health.next_probe_at = Some(Instant::now() + IDENTITY_PROBE_INTERVAL);
            }
            Err(IdentityProbeError::Unavailable { endpoint, reason }) => {
                let now = Instant::now();
                let since = *self
                    .identity_health
                    .first_unavailable_at
                    .get_or_insert_with(|| {
                        eprintln!(
                            "[provider-identity] /{endpoint} temporarily unavailable: {reason}"
                        );
                        now
                    });
                self.identity_health.failed =
                    now.duration_since(since) >= IDENTITY_UNAVAILABLE_GRACE;
                if self.identity_health.failed {
                    eprintln!("[provider-identity] runtime identity unavailable beyond grace period; endpoint=/{endpoint} reason={reason}");
                }
                self.identity_health.next_probe_at = Some(now + IDENTITY_RETRY_INTERVAL);
            }
            Err(IdentityProbeError::Mismatch { endpoint, reason }) => {
                eprintln!("[provider-identity] signed runtime identity mismatch; endpoint=/{endpoint} reason={reason}");
                self.identity_health.failed = true;
                self.identity_health.next_probe_at = Some(Instant::now() + IDENTITY_RETRY_INTERVAL);
            }
        }
        !self.identity_health.failed
    }

    fn concurrent_generation_backend(&self) -> Option<Arc<dyn ConcurrentGenerationBackend>> {
        self.loaded.as_ref().map(|loaded| {
            Arc::new(OpenAiCompatibleConcurrent {
                loaded: Arc::clone(loaded),
            }) as Arc<dyn ConcurrentGenerationBackend>
        })
    }

    fn tokenize(&self, text: &str) -> Result<Tokenization> {
        tokenize(self.loaded()?, text)
    }

    fn tokenize_request(&self, request: &GenerateRequest) -> Result<Tokenization> {
        tokenize_generation_request(self.loaded()?, request)
    }

    fn count_request_tokens(&self, request: &GenerateRequest) -> Result<u64> {
        count_generation_request_tokens(self.loaded()?, request)
    }

    fn generate(
        &mut self,
        request: GenerateRequest,
        sink: &mut dyn TokenSink,
        cancellation: &CancellationToken,
    ) -> Result<GenerateOutput> {
        generate(self.loaded()?, request, sink, cancellation)
    }
}

struct OpenAiCompatibleConcurrent {
    loaded: Arc<LoadedBackend>,
}

impl ConcurrentGenerationBackend for OpenAiCompatibleConcurrent {
    fn backend_id(&self) -> &'static str {
        "openai-compatible"
    }
    fn capacity(&self) -> usize {
        self.loaded.gate.capacity
    }

    fn tokenize(&self, text: &str) -> Result<Tokenization> {
        let tokenization = tokenize(Arc::clone(&self.loaded), text)?;
        if !text.is_empty() && tokenization.is_empty() {
            return Err(backend_error(
                "/v1/tokenize returned no tokens for non-empty input",
            ));
        }
        Ok(tokenization)
    }

    fn tokenize_request(&self, request: &GenerateRequest) -> Result<Tokenization> {
        tokenize_generation_request(Arc::clone(&self.loaded), request)
    }

    fn count_request_tokens(&self, request: &GenerateRequest) -> Result<u64> {
        count_generation_request_tokens(Arc::clone(&self.loaded), request)
    }

    fn generate(
        &self,
        request: GenerateRequest,
        sink: &mut dyn TokenSink,
        cancellation: &CancellationToken,
    ) -> Result<GenerateOutput> {
        generate(Arc::clone(&self.loaded), request, sink, cancellation)
    }
}

fn verify_live_identity(loaded: &LoadedBackend) -> std::result::Result<(), IdentityProbeError> {
    verify_models_identity(loaded)?;
    // vLLM exposes its build through a read-only public endpoint. Its development
    // endpoints also permit mutations and must remain disabled in production.
    let identity_path = match loaded.runtime.implementation.as_str() {
        "vllm" => "version",
        "llama.cpp" => "props",
        _ => "server_info",
    };
    let server_info = get_identity_json(loaded, identity_path)?;
    for (pointer, expected) in &loaded.runtime.server_info_checks {
        // A managed container's initialized cache cannot change while it runs.
        // Check the cache gauge on admission, not on each heartbeat.
        if identity_path == "version" && pointer == "/kv_cache_dtype" {
            continue;
        }
        let actual = server_info
            .pointer(pointer)
            .ok_or_else(|| IdentityProbeError::Mismatch {
                endpoint: identity_path,
                reason: format!("omitted signed identity field {pointer}"),
            })?;
        if actual != expected {
            return Err(IdentityProbeError::Mismatch {
                endpoint: identity_path,
                reason: format!("identity mismatch at {pointer}"),
            });
        }
    }
    Ok(())
}

// Only called for identity verification, never on a generated token.
fn read_identity_metrics(loaded: &LoadedBackend) -> Result<String> {
    let client = loaded.client.clone();
    let url = endpoint_url(&loaded.base_url, "metrics")?;
    run_async(move || async move {
        let mut response = client
            .get(url)
            .timeout(IDENTITY_REQUEST_TIMEOUT)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(map_http_error)?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(map_http_error)? {
            if body.len() + chunk.len() > 8 * 1024 * 1024 {
                return Err(backend_error("engine identity metrics exceed 8 MiB"));
            }
            body.extend_from_slice(&chunk);
        }
        String::from_utf8(body).map_err(|_| backend_error("engine identity metrics are not UTF-8"))
    })
}

fn vllm_cache_dtype(metrics: &str) -> Result<String> {
    let invalid = || backend_error("invalid vLLM cache configuration gauge");
    let mut dtype = None;
    for sample in metrics
        .lines()
        .filter_map(|line| line.strip_prefix("vllm:cache_config_info{"))
    {
        let (mut labels, value) = sample.rsplit_once('}').ok_or_else(invalid)?;
        if value.trim().parse::<f64>().ok() != Some(1.0) {
            return Err(invalid());
        }
        let mut current = None;
        while !labels.is_empty() {
            let (key, remainder) = labels.split_once('=').ok_or_else(invalid)?;
            let mut reader = serde_json::Deserializer::from_str(remainder).into_iter::<String>();
            let value = reader.next().and_then(|v| v.ok()).ok_or_else(invalid)?;
            if key == "cache_dtype" && current.replace(value).is_some() {
                return Err(invalid());
            }
            let rest = &remainder[reader.byte_offset()..];
            labels = if rest.is_empty() {
                rest
            } else {
                rest.strip_prefix(',').ok_or_else(invalid)?
            };
        }
        let current = current.ok_or_else(invalid)?;
        if dtype.as_ref().is_some_and(|existing| existing != &current) {
            return Err(backend_error("engines report conflicting KV cache types"));
        }
        dtype = Some(current);
    }
    dtype.ok_or_else(|| backend_error("missing vLLM cache configuration gauge"))
}

fn verify_models_identity(loaded: &LoadedBackend) -> std::result::Result<(), IdentityProbeError> {
    let models = get_identity_json(loaded, "v1/models")?;
    let entries = models
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| IdentityProbeError::Mismatch {
            endpoint: "v1/models",
            reason: "response is missing data".to_owned(),
        })?;
    let matches = entries
        .iter()
        .filter(|entry| {
            entry.get("id").and_then(Value::as_str) == Some(loaded.runtime.served_model.as_str())
        })
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(IdentityProbeError::Mismatch {
            endpoint: "v1/models",
            reason: "expected signed model ID exactly once".to_owned(),
        });
    }
    let required = if loaded.runtime.implementation == "llama.cpp" {
        vec![
            ("/meta/n_ctx", loaded.runtime.served_context),
            ("/meta/n_ctx_train", loaded.runtime.native_context),
        ]
    } else {
        vec![("/max_model_len", loaded.runtime.served_context)]
    };
    for (field, expected) in required {
        if matches[0].pointer(field).and_then(Value::as_u64) != Some(u64::from(expected)) {
            return Err(IdentityProbeError::Mismatch {
                endpoint: "v1/models",
                reason: format!("{field} differs from signed context"),
            });
        }
    }
    Ok(())
}

const TOOL_PROBE_NAME: &str = "mayhem_runtime_probe";

#[derive(Default)]
struct CapabilityToolProbe {
    observed: bool,
}

impl TokenSink for CapabilityToolProbe {
    fn on_token(&mut self, _chunk: TokenChunk) -> Result<()> {
        Ok(())
    }

    fn on_tool_call_envelope(&mut self, chunk: TokenChunk) -> Result<()> {
        let envelope: Value = serde_json::from_str(&chunk.text)?;
        let calls = envelope["tool_calls"].as_array().map(Vec::as_slice);
        if let Some([call]) = calls {
            let function = &call["function"];
            let arguments = function["arguments"]
                .as_str()
                .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok());
            self.observed = function["name"] == TOOL_PROBE_NAME && arguments == Some(json!({"ok": true}));
        }
        Ok(())
    }
}

fn preflight_capabilities(loaded: &Arc<LoadedBackend>) -> Result<BTreeSet<String>> {
    let mut proven = BTreeSet::new();
    let profile = &loaded.runtime.preflight;
    let output = generate(
        Arc::clone(loaded),
        preflight_request(
            "Reply with the single word OK.",
            profile.streaming_max_tokens,
            &profile.non_reasoning_chat_template_kwargs,
        ),
        &mut crate::NoopTokenSink,
        &CancellationToken::new(),
    )?;
    if output.text.trim().is_empty() {
        return Err(backend_error("streaming preflight returned no text"));
    }
    proven.insert("streaming".to_owned());

    if loaded.runtime.capabilities.contains("tools") {
        let mut request = preflight_request(
            "Call mayhem_runtime_probe with ok=true.",
            profile.tools_max_tokens,
            &profile.non_reasoning_chat_template_kwargs,
        );
        request.grammar = Some(GrammarSpec::ToolCall {
            tools: vec![ToolSpec {
                name: TOOL_PROBE_NAME.to_owned(),
                description: Some("Report runtime probe success".to_owned()),
                parameters: json!({
                    "type": "object",
                    "properties": {"ok": {"type": "boolean"}},
                    "required": ["ok"],
                    "additionalProperties": false,
                }),
                strict: true,
            }],
        });
        let mut probe = CapabilityToolProbe::default();
        generate(
            Arc::clone(loaded),
            request,
            &mut probe,
            &CancellationToken::new(),
        )?;
        if !probe.observed {
            return Err(backend_error(
                "tools capability preflight expected one structured mayhem_runtime_probe call with ok=true",
            ));
        }
        proven.insert("tools".to_owned());
    }

    if loaded.runtime.capabilities.contains("json") {
        let mut request = preflight_request(
            "Return a JSON object whose ok field is true.",
            profile.json_max_tokens,
            &profile.non_reasoning_chat_template_kwargs,
        );
        request.grammar = Some(GrammarSpec::JsonSchema {
            schema: json!({
                "type": "object",
                "properties": {"ok": {"type": "boolean"}},
                "required": ["ok"],
                "additionalProperties": false,
            }),
        });
        let output = generate(
            Arc::clone(loaded),
            request,
            &mut crate::NoopTokenSink,
            &CancellationToken::new(),
        )?;
        serde_json::from_str::<Value>(output.text.trim())
            .map_err(|error| backend_error(format!("JSON capability preflight failed: {error}")))?;
        proven.insert("json".to_owned());
    }

    if loaded.runtime.capabilities.contains("reasoning") {
        let request = preflight_request(
            "Think carefully, then answer 1+1.",
            profile.reasoning_max_tokens,
            &profile.reasoning_chat_template_kwargs,
        );
        let output = generate(
            Arc::clone(loaded),
            request,
            &mut crate::NoopTokenSink,
            &CancellationToken::new(),
        )?;
        if !output.text.contains("<think>") || !output.text.contains("</think>") {
            return Err(backend_error(
                "reasoning capability preflight returned no reasoning_content",
            ));
        }
        proven.insert("reasoning".to_owned());
    }

    if loaded.runtime.capabilities.contains("prefix_cache") {
        verify_prefix_cache(loaded)?;
        proven.insert("prefix_cache".to_owned());
    }

    if loaded.runtime.capabilities.contains("cancellation") {
        verify_cancellation(loaded)?;
        proven.insert("cancellation".to_owned());
    }

    if loaded.runtime.max_concurrent > 1 {
        verify_concurrency(loaded)?;
        proven.insert("concurrency".to_owned());
    }

    // Media is proven later with the signed catalog canaries, before the first
    // provider heartbeat. Preserve the claim only after those requests pass.
    for capability in ["image", "video"] {
        if loaded.runtime.capabilities.contains(capability) {
            proven.insert(format!("{capability}_pending_catalog_canary"));
        }
    }
    Ok(proven)
}

fn preflight_request(
    prompt: impl Into<String>,
    max_tokens: u32,
    chat_template_kwargs: &BTreeMap<String, Value>,
) -> GenerateRequest {
    let mut request = GenerateRequest::new(prompt).with_max_new_tokens(max_tokens);
    request
        .speciality_parameters
        .extend(chat_template_kwargs.iter().map(|(native_path, value)| {
            crate::GenerateSpecialityParameter {
                name: native_path.clone(),
                level: "signed".to_owned(),
                target: GenerateSpecialityTarget::ChatTemplateKwarg,
                native_path: native_path.clone(),
                value: value.clone(),
                max_reasoning_tokens: None,
            }
        }));
    request
}

fn verify_prefix_cache(loaded: &Arc<LoadedBackend>) -> Result<()> {
    let prefix = "Mayhem prefix cache live verification sequence. ".repeat(1_500);
    let prompt = format!("{prefix}\nReply with CACHE_OK.");
    let request = preflight_request(
        prompt,
        loaded.runtime.preflight.cache_max_tokens,
        &loaded.runtime.preflight.non_reasoning_chat_template_kwargs,
    );
    if loaded.runtime.implementation == "llama.cpp" {
        let mut body = chat_request_body(&loaded.runtime.served_model, request)?;
        body["stream"] = json!(false);
        body.as_object_mut().unwrap().remove("stream_options");
        let client = loaded.client.clone();
        let url = endpoint_url(&loaded.base_url, "v1/chat/completions")?;
        return run_async(move || async move {
            let post = || client.post(url.clone()).json(&body).send();
            let cold = json_response(post().await.map_err(map_http_error)?, "prefix-cache warmup").await?;
            let warm = json_response(post().await.map_err(map_http_error)?, "prefix-cache replay").await?;
            verify_replayed_usage(&cold, &warm)
        });
    }
    let metric = loaded
        .runtime
        .prefix_cache_metric
        .as_deref()
        .ok_or_else(|| invalid("prefix cache preflight has no signed metric"))?;
    generate(
        Arc::clone(loaded),
        request.clone(),
        &mut crate::NoopTokenSink,
        &CancellationToken::new(),
    )?;
    let between = get_text(loaded, "metrics")?;
    generate(
        Arc::clone(loaded),
        request,
        &mut crate::NoopTokenSink,
        &CancellationToken::new(),
    )?;
    let after = get_text(loaded, "metrics")?;
    verify_prefix_cache_metric_increase(metric, &between, &after)
}

// A llama.cpp processed-token counter also moves on misses. Check the replay's own
// usage so another request cannot provide evidence for this prefix.
fn verify_replayed_usage(cold: &Value, warm: &Value) -> Result<()> {
    let count = cold.pointer("/usage/prompt_tokens").and_then(Value::as_u64);
    let repeated = warm.pointer("/usage/prompt_tokens").and_then(Value::as_u64);
    let cached = warm.pointer("/usage/prompt_tokens_details/cached_tokens").and_then(Value::as_u64);
    match (count, repeated, cached) {
        (Some(input), Some(replay), Some(hit))
            if input >= 1024 && input == replay && hit <= input && hit >= input - 8 => Ok(()),
        _ => Err(backend_error("repeated prompt did not demonstrate prefix reuse in completion usage")),
    }
}

fn verify_prefix_cache_metric_increase(
    metric: &str,
    between_metrics: &str,
    after_metrics: &str,
) -> Result<()> {
    // SGLang creates the labeled counter only after the first cache hit. The
    // warm request can therefore leave the signed series absent; that is an
    // exact zero baseline. The replay must materialize the same signed series
    // and increase it, so absence after replay remains a hard failure.
    let between = prometheus_metric_sum_optional(between_metrics, metric)?.unwrap_or(0.0);
    let after = prometheus_metric_sum(after_metrics, metric)?;
    if after <= between {
        return Err(backend_error(format!(
            "prefix cache metric {metric} did not increase during repeated-prefix preflight"
        )));
    }
    Ok(())
}

fn verify_cancellation(loaded: &Arc<LoadedBackend>) -> Result<()> {
    let cancellation = CancellationToken::new();
    let sink_cancellation = cancellation.clone();
    let mut saw_token = false;
    let result = generate(
        Arc::clone(loaded),
        {
            let mut request = preflight_request(
                "Write a long technical explanation of distributed consensus.",
                loaded.runtime.preflight.cancellation_max_tokens,
                &loaded.runtime.preflight.non_reasoning_chat_template_kwargs,
            );
            request.ignore_eos = true;
            request
        },
        &mut |chunk: TokenChunk| {
            if !chunk.text.is_empty() {
                saw_token = true;
                sink_cancellation.cancel();
            }
            Ok(())
        },
        &cancellation,
    );
    if !saw_token || !matches!(result, Err(EngineError::Cancelled)) {
        return Err(backend_error(
            "cancellation capability preflight did not abort an active stream",
        ));
    }
    wait_for_scheduler_idle(loaded)?;
    let recovered = generate(
        Arc::clone(loaded),
        preflight_request(
            "Reply with RECOVERED.",
            loaded.runtime.preflight.streaming_max_tokens,
            &loaded.runtime.preflight.non_reasoning_chat_template_kwargs,
        ),
        &mut crate::NoopTokenSink,
        &CancellationToken::new(),
    )?;
    if recovered.text.trim().is_empty() {
        return Err(backend_error(
            "runtime did not recover after cancellation preflight",
        ));
    }
    Ok(())
}

fn wait_for_scheduler_idle(loaded: &LoadedBackend) -> Result<()> {
    let deadline = std::time::Instant::now() + PREFLIGHT_TIMEOUT;
    loop {
        let metrics = get_text(loaded, "metrics")?;
        let all_idle = loaded
            .runtime
            .preflight
            .cancellation_idle_metrics
            .iter()
            .map(|metric| prometheus_metric_sum(&metrics, metric))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .all(|value| value == 0.0);
        if all_idle {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(backend_error(
                "runtime scheduler did not become idle after upstream cancellation",
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn verify_concurrency(loaded: &Arc<LoadedBackend>) -> Result<()> {
    let count = usize::try_from(loaded.runtime.max_concurrent)
        .map_err(|_| invalid("max_concurrent does not fit usize"))?;
    let (started_tx, started_rx) = mpsc::channel();
    let mut releases = Vec::new();
    let mut handles = Vec::new();
    for index in 0..count {
        let backend = Arc::clone(loaded);
        let started = started_tx.clone();
        let (release_tx, release_rx) = mpsc::channel();
        releases.push(release_tx);
        handles.push(thread::spawn(move || {
            let cancellation = CancellationToken::new();
            let cancel_after_release = cancellation.clone();
            let mut first = true;
            let mut request = preflight_request(
                format!("Runtime concurrency probe {index}: explain consensus at length."),
                backend.runtime.preflight.concurrency_max_tokens,
                &backend.runtime.preflight.non_reasoning_chat_template_kwargs,
            );
            request.ignore_eos = true;
            generate(
                backend,
                request,
                &mut |chunk: TokenChunk| {
                    if first && !chunk.text.is_empty() {
                        first = false;
                        started.send(index).map_err(|_| {
                            backend_error("concurrency preflight coordinator stopped")
                        })?;
                        release_rx.recv_timeout(PREFLIGHT_TIMEOUT).map_err(|_| {
                            backend_error("concurrency preflight release timed out")
                        })?;
                        cancel_after_release.cancel();
                    }
                    Ok(())
                },
                &cancellation,
            )
        }));
    }
    drop(started_tx);
    let proof = wait_for_concurrency_proof(
        count,
        &started_rx,
        PREFLIGHT_TIMEOUT,
        Duration::from_millis(100),
        || {
            prometheus_metric_sum(
                &get_text(loaded, "metrics")?,
                &loaded.runtime.preflight.concurrency_active_metric,
            )
        },
    );
    for release in releases {
        let _ = release.send(());
    }
    let mut worker_error = None;
    for handle in handles {
        match handle.join() {
            Ok(Err(EngineError::Cancelled)) | Ok(Ok(_)) => {}
            Ok(Err(error)) if worker_error.is_none() => worker_error = Some(error),
            Err(_) if worker_error.is_none() => {
                worker_error = Some(backend_error("concurrency preflight worker panicked"));
            }
            Ok(Err(_)) | Err(_) => {}
        }
    }
    proof?;
    if let Some(error) = worker_error {
        return Err(error);
    }
    if loaded.runtime.capabilities.contains("cancellation") {
        wait_for_scheduler_idle(loaded)?;
    }
    Ok(())
}

fn wait_for_concurrency_proof<F>(
    count: usize,
    started_rx: &mpsc::Receiver<usize>,
    timeout: Duration,
    poll_interval: Duration,
    mut active_sample: F,
) -> Result<()>
where
    F: FnMut() -> Result<f64>,
{
    let deadline = std::time::Instant::now() + timeout;
    let mut started = BTreeSet::new();
    let mut peak_active = 0.0_f64;
    let mut observed_active = false;
    loop {
        loop {
            match started_rx.try_recv() {
                Ok(index) if index < count => {
                    started.insert(index);
                }
                Ok(_) => {
                    return Err(backend_error(
                        "concurrency preflight worker reported an invalid index",
                    ));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        let active = active_sample()?;
        peak_active = peak_active.max(active);
        observed_active |= active >= count as f64;
        if observed_active && started.len() == count {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(backend_error(format!(
                "runtime did not prove {count} concurrent requests: first content from {}/{count}, peak signed active metric {peak_active}",
                started.len()
            )));
        }
        thread::sleep(poll_interval);
    }
}

fn generate(
    loaded: Arc<LoadedBackend>,
    request: GenerateRequest,
    sink: &mut dyn TokenSink,
    cancellation: &CancellationToken,
) -> Result<GenerateOutput> {
    request.validate_sampling()?;
    cancellation.check()?;
    let _permit = loaded.gate.acquire(cancellation)?;
    let native_usage = mayhem_proto::is_native_deepseek_v41(&loaded.runtime.served_model);
    let body = generation_request_body(&loaded.runtime, request)?;
    let policy = StreamPolicy {
        non_reasoning_kwargs: loaded
            .runtime
            .preflight
            .non_reasoning_chat_template_kwargs
            .clone(),
        guard_infernix_tools: infernix_tool_text::enabled(&loaded.runtime.implementation, &body),
    };
    let url = endpoint_url(&loaded.base_url, "v1/chat/completions")?;
    // Unbounded delivery keeps cancellation from deadlocking behind a full
    // producer queue while the caller is unwinding after a disconnect.
    let (events_tx, events_rx) = mpsc::channel();
    let network_cancellation = cancellation.clone();
    let internal_cancellation = CancellationToken::new();
    let worker_cancellation = internal_cancellation.clone();
    let client = loaded.client.clone();
    let error_events = events_tx.clone();
    let worker = thread::spawn(move || {
        let result = run_async(move || async move {
            stream_completion(
                client,
                url,
                body,
                policy,
                network_cancellation,
                worker_cancellation,
                events_tx,
            )
            .await
        });
        if let Err(error) = result {
            let _ = error_events.send(StreamEvent::Error(error));
        }
    });
    let mut index = 0u32;
    let result = loop {
        if cancellation.is_cancelled() {
            internal_cancellation.cancel();
            break Err(EngineError::Cancelled);
        }
        match events_rx.recv_timeout(REQUEST_POLL_INTERVAL) {
            Ok(StreamEvent::Text { kind, text }) => {
                let chunk = TokenChunk {
                    index,
                    token_id: openai_compatible_pseudo_token_id(kind, &text),
                    text,
                };
                index = index.saturating_add(1);
                if let Err(error) = kind.deliver(sink, chunk) {
                    internal_cancellation.cancel();
                    break Err(error);
                }
            }
            Ok(StreamEvent::Usage {
                counters,
                final_usage,
            }) => {
                if let Err(error) = sink.on_native_usage(counters, final_usage) {
                    internal_cancellation.cancel();
                    break Err(error);
                }
            }
            Ok(StreamEvent::Complete(output)) => break Ok(output),
            Ok(StreamEvent::Error(error)) => break Err(error),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(backend_error(
                    "stream worker stopped without a terminal event",
                ));
            }
        }
    };
    internal_cancellation.cancel();
    if worker.join().is_err() && result.is_ok() {
        return Err(backend_error("stream worker panicked"));
    }
    if native_usage && cancellation.is_cancelled() {
        // The worker can parse an SSE frame just before cancellation reaches the
        // caller. Preserve the latest validated counters without delivering text.
        if let Some((counters, final_usage)) = events_rx
            .try_iter()
            .filter_map(|event| match event {
                StreamEvent::Usage {
                    counters,
                    final_usage,
                } => Some((counters, final_usage)),
                _ => None,
            })
            .last()
        {
            sink.on_native_usage(counters, final_usage)?;
        }
    }
    result
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StreamTextKind {
    Content,
    Reasoning,
    Synthetic,
    ToolCallEnvelope,
}

impl StreamTextKind {
    fn deliver(self, sink: &mut dyn TokenSink, chunk: TokenChunk) -> Result<()> {
        match self {
            Self::ToolCallEnvelope => sink.on_tool_call_envelope(chunk),
            Self::Synthetic => sink.on_reasoning_delimiter(chunk),
            Self::Reasoning | Self::Content => sink.on_token(chunk),
        }
    }

    fn domain(self) -> &'static [u8] {
        match self {
            Self::Content => b"content",
            Self::Reasoning => b"reasoning",
            Self::Synthetic | Self::ToolCallEnvelope => b"synthetic",
        }
    }
}

fn openai_compatible_pseudo_token_id(kind: StreamTextKind, text: &str) -> i32 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mayhem-openai-compatible-sse-pseudo-token-v1\0");
    hasher.update(kind.domain());
    hasher.update(b"\0");
    hasher.update(&u64::try_from(text.len()).unwrap_or(u64::MAX).to_be_bytes());
    hasher.update(text.as_bytes());
    let bytes: [u8; 4] = hasher.finalize().as_bytes()[..4].try_into().unwrap();
    let token_id = i32::from_be_bytes(bytes);
    if token_id == 0 {
        1
    } else {
        token_id
    }
}

enum StreamEvent {
    Text {
        kind: StreamTextKind,
        text: String,
    },
    Usage {
        counters: UsageCounters,
        final_usage: bool,
    },
    Complete(GenerateOutput),
    Error(EngineError),
}

fn uses_deepseek_stream_usage(body: &Value) -> bool {
    body.get("return_progress") == Some(&Value::Bool(true))
        && body.get("model").and_then(Value::as_str).is_some_and(mayhem_proto::is_native_deepseek_v41)
}

#[derive(Default)]
struct StreamPolicy {
    non_reasoning_kwargs: BTreeMap<String, Value>,
    guard_infernix_tools: bool,
}

async fn stream_completion(
    client: Client,
    url: Url,
    body: Value,
    policy: StreamPolicy,
    cancellation: CancellationToken,
    internal_cancellation: CancellationToken,
    events: mpsc::Sender<StreamEvent>,
) -> Result<()> {
    let StreamPolicy {
        non_reasoning_kwargs,
        guard_infernix_tools,
    } = policy;
    let first = stream_completion_attempt(
        &client,
        &url,
        &body,
        guard_infernix_tools,
        &cancellation,
        &internal_cancellation,
        &events,
    )
    .await?;
    // A second native attempt can render and cache a different prompt. Leave
    // recovery to the session layer so a single receipt keeps one input split.
    let output = if !uses_deepseek_stream_usage(&body)
        && first.unexecuted_reasoning_tool_call
        && first.advertised_reasoning_tool_call
        && first.output.finish_reason == FinishReason::Stop
        && non_reasoning_kwargs.get("enable_thinking") == Some(&Value::Bool(false))
        && body
            .get("chat_template_kwargs")
            .and_then(|kwargs| kwargs.get("enable_thinking"))
            != Some(&Value::Bool(false))
        && body.get("reasoning_effort").is_none()
        && body
            .pointer("/chat_template_kwargs/reasoning_effort")
            .is_none()
        && body.get("tool_choice") != Some(&Value::String("none".to_owned()))
        && body.get("response_format").is_none()
    {
        // A complete tool instruction in unfinished reasoning is not an
        // executable call. Retry this one turn with the runtime's already
        // proven non-reasoning profile; never promote private thought to a tool.
        let mut retry_body = body.clone();
        let retry = retry_body
            .as_object_mut()
            .ok_or_else(|| backend_error("chat request body is not an object"))?;
        let original_limit = retry
            .get("max_tokens")
            .and_then(Value::as_u64)
            .ok_or_else(|| backend_error("chat request has no output token limit"))?;
        let used = u64::from(first.output.usage.completion_tokens);
        if used == 0 || original_limit.saturating_sub(used) < 32 {
            return Err(backend_error(
                "unexecuted reasoning tool call left no verifiable recovery budget",
            ));
        }
        retry.insert("max_tokens".to_owned(), json!(original_limit - used));
        let template = retry
            .entry("chat_template_kwargs")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| backend_error("chat template kwargs are not an object"))?;
        template.extend(non_reasoning_kwargs);
        let second = stream_completion_attempt(
            &client,
            &url,
            &retry_body,
            guard_infernix_tools,
            &cancellation,
            &internal_cancellation,
            &events,
        )
        .await?;
        if second.unexecuted_reasoning_tool_call
            || (!second.has_tool_calls && !second.has_visible_content)
        {
            return Err(backend_error(
                "tool-call recovery returned neither a structured call nor an answer",
            ));
        }
        if u64::from(second.output.usage.completion_tokens) > original_limit - used {
            return Err(backend_error(
                "tool-call recovery exceeded the original output token limit",
            ));
        }
        combine_recovered_output(first.output, second.output)
    } else if first.unexecuted_reasoning_tool_call {
        return Err(backend_error(
            "runtime returned an unexecuted tool call inside reasoning",
        ));
    } else {
        first.output
    };
    let _ = events.send(StreamEvent::Complete(output));
    Ok(())
}

struct StreamAttempt {
    output: GenerateOutput,
    has_tool_calls: bool,
    has_visible_content: bool,
    unexecuted_reasoning_tool_call: bool,
    advertised_reasoning_tool_call: bool,
}

fn combine_recovered_output(mut first: GenerateOutput, second: GenerateOutput) -> GenerateOutput {
    first.generation_timing = match (first.generation_timing, second.generation_timing) {
        (Some(first), Some(second)) => Some(crate::GenerationTiming {
            first_output: first.first_output,
            last_output: second.last_output,
        }),
        _ => None,
    };
    first.text.push_str(&second.text);
    first.usage.completion_tokens = first
        .usage
        .completion_tokens
        .saturating_add(second.usage.completion_tokens);
    first.usage.reasoning_tokens = first
        .usage
        .reasoning_tokens
        .saturating_add(second.usage.reasoning_tokens);
    first.usage.total_tokens = first
        .usage
        .prompt_tokens
        .saturating_add(first.usage.completion_tokens);
    first.finish_reason = second.finish_reason;
    first
}

async fn stream_completion_attempt(
    client: &Client,
    url: &Url,
    body: &Value,
    guard_infernix_tools: bool,
    cancellation: &CancellationToken,
    internal_cancellation: &CancellationToken,
    events: &mpsc::Sender<StreamEvent>,
) -> Result<StreamAttempt> {
    let response = tokio::select! {
        () = wait_cancelled(&cancellation, &internal_cancellation) => {
            return Err(EngineError::Cancelled);
        }
        response = client.post(url.clone()).json(body).send() => response.map_err(map_http_error)?,
    };
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(backend_error(format!(
            "chat completion returned HTTP {status}: {}",
            bounded_error_text(&body)
        )));
    }
    let mut bytes = response.bytes_stream();
    let mut pending = Vec::new();
    let mut collector = StreamCollector {
        tool_text: guard_infernix_tools.then(infernix_tool_text::Guard::default),
        ..StreamCollector::default()
    };
    if uses_deepseek_stream_usage(body) {
        let max_output = body
            .get("max_tokens")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| backend_error("DeepSeek request has no valid output token limit"))?;
        collector.native_usage = Some(deepseek_usage::StreamUsage::new(max_output));
    }
    loop {
        let next = tokio::select! {
            () = wait_cancelled(&cancellation, &internal_cancellation) => {
                return Err(EngineError::Cancelled);
            }
            next = bytes.next() => next,
        };
        let Some(next) = next else { break };
        let chunk = next.map_err(map_http_error)?;
        if push_sse_bytes(&mut pending, &chunk, &mut collector, events)? {
            if output_shape_diagnostics_enabled()
                && OUTPUT_SHAPE_DIAGNOSTIC_EMITTED.load(Ordering::Relaxed)
                    < OUTPUT_SHAPE_DIAGNOSTIC_LIMIT
            {
                log_native_response_shape(collector.response_shape());
            }
            return Ok(StreamAttempt {
                unexecuted_reasoning_tool_call: collector.unexecuted_reasoning_tool_call(body),
                advertised_reasoning_tool_call: collector.advertised_reasoning_tool_call(body),
                has_tool_calls: !collector.tool_calls.is_empty(),
                has_visible_content: !collector.text.trim().is_empty(),
                output: collector.finish(events)?,
            });
        }
    }
    Err(backend_error("chat completion stream ended before [DONE]"))
}

fn push_sse_bytes(
    pending: &mut Vec<u8>,
    bytes: &[u8],
    collector: &mut StreamCollector,
    events: &mpsc::Sender<StreamEvent>,
) -> Result<bool> {
    pending.extend_from_slice(bytes);
    while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
        let line = pending.drain(..=newline).collect::<Vec<_>>();
        let line = std::str::from_utf8(&line)
            .map_err(|_| backend_error("chat completion SSE line was not UTF-8"))?;
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim();
            if data == "[DONE]" {
                return Ok(true);
            }
            if !data.is_empty() {
                let value: Value = serde_json::from_str(data).map_err(|error| {
                    backend_error(format!("invalid chat completion SSE JSON: {error}"))
                })?;
                collector.push(value, events)?;
            }
        }
    }
    Ok(false)
}

#[derive(Default)]
struct StreamCollector {
    tool_text: Option<infernix_tool_text::Guard>,
    generation_timing: Option<crate::GenerationTiming>,
    text: String,
    reasoning: String,
    reasoning_open: bool,
    reasoning_closed: bool,
    tool_calls: BTreeMap<usize, ToolCallAccumulator>,
    usage: UsageCounters,
    native_usage: Option<deepseek_usage::StreamUsage>,
    finish_reason: Option<FinishReason>,
    native_finish_reason: Option<&'static str>,
}

#[derive(Default)]
struct ToolCallAccumulator {
    id: String,
    name: String,
    arguments: String,
    argument_fragment_bytes: usize,
}

impl StreamCollector {
    fn response_shape(&self) -> NativeResponseShape {
        let native_arguments_valid_json = self.tool_calls.values().all(|call| {
            serde_json::from_str::<Value>(&call.arguments)
                .is_ok_and(|arguments| arguments.is_object())
        });
        // Check the escaped envelope delivered to Core separately from the
        // native SSE argument string. The fragment byte count proves that the
        // stream join did not drop bytes; neither check retains argument text.
        let envelope_arguments_valid_json = self.tool_calls.values().all(|call| {
            serde_json::to_string(&json!({
                "tool_calls": [{"function": {"arguments": call.arguments}}]
            }))
            .ok()
            .and_then(|envelope| serde_json::from_str::<Value>(&envelope).ok())
            .and_then(|parsed| {
                parsed["tool_calls"][0]["function"]["arguments"]
                    .as_str()
                    .map(str::to_owned)
            })
            .is_some_and(|arguments| {
                serde_json::from_str::<Value>(&arguments).is_ok_and(|value| value.is_object())
            })
        });
        NativeResponseShape {
            finish_reason: self.native_finish_reason.unwrap_or("missing"),
            content_bytes: self.text.len(),
            reasoning_bytes: self.reasoning.len(),
            tool_calls: self.tool_calls.len(),
            fragment_bytes_match: self
                .tool_calls
                .values()
                .all(|call| call.argument_fragment_bytes == call.arguments.len()),
            native_arguments_valid_json,
            envelope_arguments_valid_json,
        }
    }

    fn unexecuted_reasoning_tool_call(&self, body: &Value) -> bool {
        if !self.tool_calls.is_empty()
            || !self.text.trim().is_empty()
            || self.finish_reason.is_none()
            || body.get("tools").and_then(Value::as_array).is_none()
        {
            return false;
        }
        let reasoning = self.reasoning.trim_end();
        (reasoning.contains("<tool_calls>") && reasoning.ends_with("</tool_calls>"))
            || (reasoning.contains("<tool_call>") && reasoning.ends_with("</tool_call>"))
    }

    fn advertised_reasoning_tool_call(&self, body: &Value) -> bool {
        let names = self
            .reasoning
            .split("<function=")
            .skip(1)
            .filter_map(|rest| rest.split_once('>').map(|(name, _)| name.trim()))
            .collect::<Vec<_>>();
        if names.is_empty() {
            return false;
        }
        body.get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| {
                names.iter().all(|name| {
                    tools.iter().any(|tool| {
                        tool.get("function")
                            .and_then(|function| function.get("name"))
                            .and_then(Value::as_str)
                            == Some(*name)
                    })
                })
            })
    }

    fn push(&mut self, value: Value, events: &mpsc::Sender<StreamEvent>) -> Result<()> {
        if let Some(native_usage) = &mut self.native_usage {
            if let Some((counters, final_usage)) = native_usage.observe(&value)? {
                if final_usage
                    && counters.completion_tokens == 0
                    && self.generation_timing.is_some()
                {
                    return Err(backend_error(
                        "DeepSeek reported zero generated tokens after output",
                    ));
                }
                events
                    .send(StreamEvent::Usage {
                        counters,
                        final_usage,
                    })
                    .map_err(|_| EngineError::Cancelled)?;
            }
        } else if let Some(usage) = value.get("usage") {
            self.usage = parse_usage(usage);
        }
        for choice in value
            .get("choices")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                // This is a terminal guard signal, including when a partial tool
                // has been buffered. Never finalize or retry the partial response.
                if reason == "content_repetition" {
                    return Err(EngineError::OutputRepetition);
                }
                self.native_finish_reason = Some(match reason {
                    "stop" => "stop",
                    "length" => "length",
                    "tool_calls" => "tool_calls",
                    "content_filter" => "content_filter",
                    _ => "other",
                });
                self.finish_reason = Some(if reason == "length" {
                    FinishReason::Length
                } else {
                    FinishReason::Stop
                });
            }
            let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
                continue;
            };
            // Observe native output before buffering tools or adding synthetic tags.
            // Roles, usage-only events and keepalives do not start the decode clock.
            let reasoning = ["reasoning_content", "reasoning"].iter().find_map(|key| {
                delta
                    .get(*key)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            });
            let has_output = reasoning.is_some()
                || delta
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
                || delta
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|calls| {
                        calls.iter().any(|call| {
                            call.get("function").is_some_and(|function| {
                                ["name", "arguments"].iter().any(|key| {
                                    function
                                        .get(*key)
                                        .and_then(Value::as_str)
                                        .is_some_and(|text| !text.is_empty())
                                })
                            })
                        })
                    });
            if has_output {
                let now = Instant::now();
                self.generation_timing
                    .get_or_insert(crate::GenerationTiming {
                        first_output: now,
                        last_output: now,
                    })
                    .last_output = now;
            }
            if let Some(reasoning) = reasoning {
                if !self.reasoning_open {
                    self.reasoning_open = true;
                    events
                        .send(StreamEvent::Text {
                            kind: StreamTextKind::Synthetic,
                            text: "<think>".to_owned(),
                        })
                        .map_err(|_| EngineError::Cancelled)?;
                }
                self.reasoning.push_str(reasoning);
                events
                    .send(StreamEvent::Text {
                        kind: StreamTextKind::Reasoning,
                        text: reasoning.to_owned(),
                    })
                    .map_err(|_| EngineError::Cancelled)?;
            }
            if let Some(content) = delta.get("content").and_then(Value::as_str) {
                if !content.is_empty() {
                    self.close_reasoning(events)?;
                    self.text.push_str(content);
                    if let Some(guard) = &mut self.tool_text {
                        guard.push(&self.text, events)?;
                    } else {
                        infernix_tool_text::send_content(content, events)?;
                    }
                }
            }
            for call in delta
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
                let index = usize::try_from(index)
                    .map_err(|_| backend_error("tool call index does not fit usize"))?;
                let target = self.tool_calls.entry(index).or_default();
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    target.id.push_str(id);
                }
                if let Some(function) = call.get("function") {
                    if let Some(name) = function.get("name").and_then(Value::as_str) {
                        target.name.push_str(name);
                    }
                    if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                        target.argument_fragment_bytes = target
                            .argument_fragment_bytes
                            .saturating_add(arguments.len());
                        target.arguments.push_str(arguments);
                    }
                }
            }
        }
        Ok(())
    }

    fn close_reasoning(&mut self, events: &mpsc::Sender<StreamEvent>) -> Result<()> {
        if self.reasoning_open && !self.reasoning_closed {
            self.reasoning_closed = true;
            events
                .send(StreamEvent::Text {
                    kind: StreamTextKind::Synthetic,
                    text: "</think>".to_owned(),
                })
                .map_err(|_| EngineError::Cancelled)?;
        }
        Ok(())
    }

    fn finish(mut self, events: &mpsc::Sender<StreamEvent>) -> Result<GenerateOutput> {
        if let Some(native_usage) = &self.native_usage {
            self.usage = native_usage
                .final_usage
                .ok_or_else(|| backend_error("DeepSeek stream ended without final native usage"))?;
        }
        if let Some(guard) = self.tool_text.take() {
            guard.finish(&self.text, events)?;
        }
        self.close_reasoning(events)?;
        let mut output = mayhem_proto::openai_compatible_canary_output(&self.reasoning, &self.text);
        if !self.tool_calls.is_empty() {
            let calls = self
                .tool_calls
                .into_values()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": call.arguments,
                        }
                    })
                })
                .collect::<Vec<_>>();
            let envelope = serde_json::to_string(&json!({"tool_calls": calls}))?;
            events
                .send(StreamEvent::Text {
                    kind: StreamTextKind::ToolCallEnvelope,
                    text: envelope.clone(),
                })
                .map_err(|_| EngineError::Cancelled)?;
            output.push_str(&envelope);
        }
        Ok(GenerateOutput {
            generation_timing: self.generation_timing,
            text: output,
            usage: self.usage,
            finish_reason: self.finish_reason.unwrap_or(FinishReason::Stop),
        })
    }
}

fn generation_request_body(
    runtime: &OpenAiCompatibleRuntimeBinding,
    request: GenerateRequest,
) -> Result<Value> {
    let mut request = request;
    if matches!(runtime.implementation.as_str(), "vllm" | "infernix") {
        normalize_vllm_reasoning_history(&mut request.messages)?;
    }
    let mut body = chat_request_body(&runtime.served_model, request)?;
    if runtime.implementation == "infernix" {
        // Infernix accepts "none" as an effort but forwards that spelling to
        // Qwen4's template, which accepts only "off". Both layers implement
        // the boolean switch. Never send two different thinking directives.
        if let Some(kwargs) = body.get_mut("chat_template_kwargs").and_then(Value::as_object_mut) {
            if matches!(kwargs.get("reasoning_effort").and_then(Value::as_str), Some("off" | "none")) {
                if kwargs.get("enable_thinking").is_some_and(|x| x.as_bool() != Some(false)) {
                    return Err(invalid("Infernix reasoning off conflicts with enable_thinking"));
                }
                kwargs.remove("reasoning_effort");
                kwargs.insert("enable_thinking".to_owned(), json!(false));
            }
        }
    }
    if mayhem_proto::is_native_deepseek_v41(&runtime.served_model) {
        if runtime.implementation != "llama.cpp"
            || runtime.runtime_id != DEEPSEEK_RUNTIME_ID
            || runtime.runtime_revision != DEEPSEEK_RUNTIME_REVISION
        {
            return Err(invalid(
                "DeepSeek native accounting requires the pinned llama.cpp runtime",
            ));
        }
        body["return_progress"] = json!(true);
        body["timings_per_token"] = json!(true);
    }
    Ok(body)
}

fn chat_request_body(model: &str, request: GenerateRequest) -> Result<Value> {
    let qwen4 = mayhem_proto::is_native_qwen4(model);
    let messages = if request.messages.is_empty() {
        vec![json!({"role": "user", "content": request.prompt})]
    } else {
        normalize_openai_chat_messages(request.messages, mayhem_proto::uses_inline_mp4_frame_count(model))?
    };
    let mut body = Map::from_iter([
        ("model".to_owned(), json!(model)),
        ("messages".to_owned(), Value::Array(messages)),
        ("max_tokens".to_owned(), json!(request.max_new_tokens)),
        ("stream".to_owned(), json!(true)),
        ("stream_options".to_owned(), json!({"include_usage": true})),
    ]);
    insert_optional(&mut body, "temperature", request.temperature);
    insert_optional(&mut body, "top_p", request.top_p);
    insert_optional(&mut body, "top_k", request.top_k);
    insert_optional(&mut body, "min_p", request.min_p);
    insert_optional(&mut body, "repetition_penalty", request.repeat_penalty);
    insert_optional(&mut body, "frequency_penalty", request.frequency_penalty);
    insert_optional(&mut body, "presence_penalty", request.presence_penalty);
    insert_optional(&mut body, "seed", request.seed);
    if !request.stop.is_empty() {
        body.insert("stop".to_owned(), json!(request.stop));
    }
    if request.ignore_eos {
        body.insert("ignore_eos".to_owned(), json!(true));
    }
    if !request.tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(request.tools));
    }
    if let Some(parallel) = request.parallel_tool_calls {
        body.insert("parallel_tool_calls".to_owned(), json!(parallel));
    }
    if let Some(grammar) = request.grammar {
        match grammar {
            GrammarSpec::JsonSchema { schema } => {
                body.insert(
                    "response_format".to_owned(),
                    json!({
                        "type": "json_schema",
                        "json_schema": {"name": "mayhem_response", "schema": schema, "strict": true}
                    }),
                );
            }
            GrammarSpec::ToolCall { tools } => {
                if !body.contains_key("tools") {
                    body.insert(
                        "tools".to_owned(),
                        Value::Array(tools.into_iter().map(openai_tool).collect()),
                    );
                }
                body.insert("tool_choice".to_owned(), json!("required"));
            }
            GrammarSpec::Gbnf { .. } => {
                return Err(EngineError::InvalidRequest(
                    "OpenAI-compatible runtimes do not have a portable GBNF request field"
                        .to_owned(),
                ));
            }
        }
    }
    let mut template_kwargs = Map::new();
    for parameter in request.speciality_parameters {
        if qwen4
            && matches!(
                parameter.native_path.as_str(),
                "media_io_kwargs" | "mm_processor_kwargs"
            )
        {
            return Err(invalid("Qwen4 does not accept raw multimodal runtime options"));
        }
        match parameter.target {
            GenerateSpecialityTarget::ChatTemplateKwarg => {
                template_kwargs.insert(parameter.native_path, parameter.value);
            }
            GenerateSpecialityTarget::SamplingParameter
            | GenerateSpecialityTarget::BackendParameter => {
                body.insert(parameter.native_path, parameter.value);
            }
            GenerateSpecialityTarget::PromptSuffix => {
                return Err(EngineError::InvalidRequest(
                    "OpenAI-compatible message requests cannot append a prompt suffix".to_owned(),
                ));
            }
        }
    }
    if mayhem_proto::is_native_deepseek_v41(model) {
        apply_deepseek_thinking(&mut template_kwargs)?;
    }
    if !template_kwargs.is_empty() {
        body.insert(
            "chat_template_kwargs".to_owned(),
            Value::Object(template_kwargs),
        );
    }
    Ok(Value::Object(body))
}

fn apply_deepseek_thinking(kwargs: &mut Map<String, Value>) -> Result<()> {
    let enabled = match kwargs.get("enable_thinking") {
        Some(Value::Bool(enabled)) => Some(*enabled),
        None => None,
        Some(_) => return Err(invalid("DeepSeek enable_thinking must be a boolean")),
    };
    let Some(effort) = kwargs.get("reasoning_effort") else {
        return Ok(());
    };
    let effort = match mayhem_proto::DeepSeekReasoningEffort::from_native_value(effort)
        .map_err(invalid)?
    {
        mayhem_proto::DeepSeekReasoningEffort::Off => {
            if enabled == Some(true) {
                return Err(invalid(
                    "DeepSeek enable_thinking conflicts with reasoning_effort=off",
                ));
            }
            kwargs.remove("reasoning_effort");
            kwargs.insert("enable_thinking".to_owned(), json!(false));
            return Ok(());
        }
        mayhem_proto::DeepSeekReasoningEffort::Enabled(effort) => effort,
    };
    kwargs.insert("enable_thinking".to_owned(), json!(enabled.unwrap_or(true)));
    kwargs.insert("reasoning_effort".to_owned(), json!(effort));
    Ok(())
}

fn normalize_openai_chat_messages(mut messages: Vec<Value>, inline_mp4: bool) -> Result<Vec<Value>> {
    for (message_index, message) in messages.iter_mut().enumerate() {
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for (part_index, part) in parts.iter_mut().enumerate() {
            let part_type = part.get("type").and_then(Value::as_str);
            if inline_mp4 && matches!(part_type, Some("video_url" | "input_video")) {
                return Err(invalid(
                    "this model accepts video through the inline video content part",
                ));
            }
            if part_type != Some("video") {
                continue;
            }
            let video = part
                .get("video")
                .filter(|video| video.is_object())
                .ok_or_else(|| {
                    EngineError::InvalidRequest(format!(
                        "message {message_index} content part {part_index} has no video descriptor"
                    ))
                })?;
            if inline_mp4 {
                mayhem_proto::validated_inline_mp4_video(video, u64::MAX, u64::MAX)
                    .map_err(invalid)?;
            }
            let url = match (
                video.get("url").and_then(Value::as_str),
                video.get("data").and_then(Value::as_str),
            ) {
                (Some(url), None) if !url.trim().is_empty() => url.to_owned(),
                (None, Some(data)) if !data.is_empty() => {
                    let content_type = video
                        .get("content_type")
                        .and_then(Value::as_str)
                        .filter(|content_type| valid_video_content_type(content_type))
                        .ok_or_else(|| {
                            EngineError::InvalidRequest(format!(
                                "message {message_index} content part {part_index} has no valid video content_type"
                            ))
                        })?;
                    format!("data:{content_type};base64,{data}")
                }
                (Some(_), Some(_)) => {
                    return Err(EngineError::InvalidRequest(format!(
                        "message {message_index} content part {part_index} has ambiguous video data and url"
                    )));
                }
                _ => {
                    return Err(EngineError::InvalidRequest(format!(
                        "message {message_index} content part {part_index} has no usable video data or url"
                    )));
                }
            };
            *part = json!({"type": "video_url", "video_url": {"url": url}});
        }
    }
    Ok(messages)
}

fn valid_video_content_type(content_type: &str) -> bool {
    content_type.strip_prefix("video/").is_some_and(|subtype| {
        !subtype.is_empty()
            && subtype.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(
                        byte,
                        b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                    )
            })
    })
}

fn openai_tool(tool: ToolSpec) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
            "strict": tool.strict,
        }
    })
}

fn insert_optional<T: Serialize>(body: &mut Map<String, Value>, key: &str, value: Option<T>) {
    if let Some(value) = value {
        body.insert(key.to_owned(), json!(value));
    }
}

fn tokenize(loaded: Arc<LoadedBackend>, text: &str) -> Result<Tokenization> {
    if loaded.runtime.implementation == "llama.cpp" {
        let body = json!({"content": text, "add_special": false, "parse_special": true});
        return post_tokenize(&loaded, "tokenize", body);
    }
    let path = if loaded.runtime.implementation == "vllm" {
        "tokenize"
    } else {
        "v1/tokenize"
    };
    let body = json!({"model": loaded.runtime.served_model, "prompt": text});
    post_tokenize(&loaded, path, body)
}

fn tokenize_generation_request(
    loaded: Arc<LoadedBackend>,
    request: &GenerateRequest,
) -> Result<Tokenization> {
    let tokenization = if loaded.runtime.implementation == "llama.cpp" {
        tokenize_llama_chat(&loaded, request)?
    } else if loaded.runtime.implementation == "infernix" {
        // Include tool schemas, history, media and template controls exactly
        // as generated. The owned runtime supplies IDs from its own renderer.
        let body = generation_request_body(&loaded.runtime, request.clone())?;
        post_tokenize(&loaded, "v1/tokenize", body)?
    } else if loaded.runtime.implementation == "vllm" && !request.messages.is_empty() {
        let body = vllm_chat_tokenize_body(&loaded.runtime.served_model, request)?;
        post_tokenize(&loaded, "tokenize", body)?
    } else {
        if request.prompt.is_empty() {
            return Err(invalid("tokenization requires a rendered prompt"));
        }
        tokenize(loaded, &request.prompt)?
    };
    if tokenization.is_empty() {
        return Err(backend_error(
            "engine returned no tokens for the supplied request",
        ));
    }
    Ok(tokenization)
}

fn count_generation_request_tokens(
    loaded: Arc<LoadedBackend>,
    request: &GenerateRequest,
) -> Result<u64> {
    if loaded.runtime.implementation != "llama.cpp" {
        return Ok(tokenize_generation_request(loaded, request)?.len() as u64);
    }
    if !request.media.is_empty() && !llama_chat_has_media(request) {
        return Err(EngineError::InvalidRequest(
            "llama.cpp chat media must be included in the message content".to_owned(),
        ));
    }
    let body = chat_request_body(&loaded.runtime.served_model, request.clone())?;
    let response = post_json(&loaded, "v1/chat/completions/input_tokens", body)?;
    response
        .get("input_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            backend_error("/v1/chat/completions/input_tokens returned invalid input_tokens")
        })
}

fn llama_chat_has_media(request: &GenerateRequest) -> bool {
    request
        .messages
        .iter()
        .filter_map(|message| message.get("content").and_then(Value::as_array))
        .flatten()
        .any(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some(
                    "image_url" | "image" | "input_audio" | "audio" | "input_video" | "video_url"
                        | "video"
                )
            )
        })
}

fn tokenize_llama_chat(loaded: &LoadedBackend, request: &GenerateRequest) -> Result<Tokenization> {
    // The rendered prompt carries media markers. /tokenize only returns text IDs.
    if !request.media.is_empty() || llama_chat_has_media(request) {
        return Err(EngineError::InvalidRequest(
            "llama.cpp does not expose token IDs for multimodal requests".to_owned(),
        ));
    }
    let body = chat_request_body(&loaded.runtime.served_model, request.clone())?;
    let response = post_json(loaded, "apply-template", body)?;
    let prompt = response
        .get("prompt")
        .and_then(Value::as_str)
        .ok_or_else(|| backend_error("/apply-template response is missing a string prompt"))?;
    post_tokenize(
        loaded,
        "tokenize",
        json!({"content": prompt, "add_special": true, "parse_special": true}),
    )
}

fn normalize_vllm_reasoning_history(messages: &mut [Value]) -> Result<()> {
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(fields) = message.as_object_mut() else {
            continue;
        };
        if let Some(alias) = fields.remove("reasoning_content").filter(|v| !v.is_null()) {
            if !alias.is_string()
                || fields
                    .get("reasoning")
                    .is_some_and(|value| !value.is_null() && value != &alias)
            {
                return Err(invalid(
                    "assistant reasoning history must be a single unambiguous string",
                ));
            }
            // The chat route accepts both aliases but vLLM's tokenizer only
            // retains reasoning. Canonicalizing both preserves identical input.
            fields.insert("reasoning".into(), alias);
        }
    }
    Ok(())
}

fn vllm_chat_tokenize_body(model: &str, request: &GenerateRequest) -> Result<Value> {
    // vLLM's tokenization and generation paths must see identical renderer inputs.
    // The pinned TokenizeChatRequest schema does not accept sampling or streaming fields.
    let mut request = request.clone();
    normalize_vllm_reasoning_history(&mut request.messages)?;
    let mut body = chat_request_body(model, request)?;
    body.as_object_mut().unwrap().retain(|key, _| {
        matches!(
            key.as_str(),
            "model"
                | "messages"
                | "tools"
                | "chat_template_kwargs"
                | "response_format"
                | "media_io_kwargs"
                | "mm_processor_kwargs"
                | "continue_final_message"
                | "add_generation_prompt"
                | "add_special_tokens"
        )
    });
    Ok(body)
}

fn post_tokenize(loaded: &LoadedBackend, path: &'static str, body: Value) -> Result<Tokenization> {
    let response = post_json(loaded, path, body)?;
    let tokens = response
        .get("tokens")
        .and_then(Value::as_array)
        .ok_or_else(|| backend_error("/v1/tokenize response is missing tokens"))?;
    let token_ids = tokens
        .iter()
        .map(|token| {
            token
                .as_i64()
                .and_then(|token| i32::try_from(token).ok())
                .ok_or_else(|| backend_error("/v1/tokenize returned a token outside i32"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Tokenization { token_ids })
}

fn post_json(loaded: &LoadedBackend, path: &'static str, body: Value) -> Result<Value> {
    let client = loaded.client.clone();
    let url = endpoint_url(&loaded.base_url, path)?;
    run_async(move || async move {
        let response = client
            .post(url)
            .json(&body)
            .send()
            .await
            .map_err(map_http_error)?;
        json_response(response, path).await
    })
}

fn get_identity_json(
    loaded: &LoadedBackend,
    path: &'static str,
) -> std::result::Result<Value, IdentityProbeError> {
    let client = loaded.client.clone();
    let url =
        endpoint_url(&loaded.base_url, path).map_err(|error| IdentityProbeError::Unavailable {
            endpoint: path,
            reason: error.to_string(),
        })?;
    run_async(move || async move {
        let response = client
            .get(url)
            .timeout(IDENTITY_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    backend_error("request timed out")
                } else if error.is_connect() {
                    backend_error("connection failed")
                } else {
                    backend_error("request failed")
                }
            })?;
        if !response.status().is_success() {
            return Err(backend_error(format!(
                "HTTP {}",
                response.status().as_u16()
            )));
        }
        response
            .json()
            .await
            .map_err(|_| backend_error("invalid JSON response"))
    })
    .map_err(|error| IdentityProbeError::Unavailable {
        endpoint: path,
        reason: error.to_string(),
    })
}

fn get_text(loaded: &LoadedBackend, path: &str) -> Result<String> {
    let client = loaded.client.clone();
    let url = endpoint_url(&loaded.base_url, path)?;
    let label = path.to_owned();
    run_async(move || async move {
        let response = client.get(url).send().await.map_err(map_http_error)?;
        if !response.status().is_success() {
            return Err(backend_error(format!(
                "/{label} returned HTTP {}",
                response.status()
            )));
        }
        response.text().await.map_err(map_http_error)
    })
}

async fn json_response(response: reqwest::Response, label: &str) -> Result<Value> {
    if !response.status().is_success() {
        return Err(backend_error(format!(
            "{label} returned HTTP {}",
            response.status()
        )));
    }
    response.json().await.map_err(map_http_error)
}

fn endpoint_url(base: &Url, path: &str) -> Result<Url> {
    base.join(path)
        .map_err(|error| invalid(format!("invalid endpoint path {path}: {error}")))
}

fn validate_loopback_base_url(value: &str) -> Result<Url> {
    let mut url = Url::parse(value)
        .map_err(|error| invalid(format!("invalid OpenAI-compatible base URL: {error}")))?;
    if url.scheme() != "http" {
        return Err(invalid("OpenAI-compatible base URL must use loopback HTTP"));
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(invalid(
            "OpenAI-compatible base URL must be a bare origin without credentials, path, query, or fragment",
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| invalid("OpenAI-compatible base URL is missing an IP host"))?;
    let ip = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .map_err(|_| invalid("OpenAI-compatible base URL host must be a loopback IP literal"))?;
    if !ip.is_loopback() {
        return Err(invalid(
            "OpenAI-compatible base URL host must be a loopback IP literal",
        ));
    }
    if url.port().is_none() {
        return Err(invalid(
            "OpenAI-compatible base URL must include an explicit port",
        ));
    }
    url.set_path("/");
    Ok(url)
}

fn prometheus_metric_sum(metrics: &str, metric: &str) -> Result<f64> {
    prometheus_metric_sum_optional(metrics, metric)?.ok_or_else(|| {
        backend_error(format!(
            "/metrics omitted signed prefix cache metric {metric}"
        ))
    })
}

fn prometheus_metric_sum_optional(metrics: &str, metric: &str) -> Result<Option<f64>> {
    let mut found = false;
    let mut total = 0.0;
    for line in metrics.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix(metric) else {
            continue;
        };
        if !rest.starts_with('{') && !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let value = line
            .split_whitespace()
            .last()
            .and_then(|value| value.parse::<f64>().ok())
            .ok_or_else(|| backend_error(format!("metric {metric} has an invalid sample")))?;
        found = true;
        total += value;
    }
    Ok(found.then_some(total))
}

fn parse_usage(value: &Value) -> UsageCounters {
    let u32_field = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0)
    };
    let reasoning_tokens = value
        .pointer("/completion_tokens_details/reasoning_tokens")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0);
    let vision_tokens = value
        .pointer("/prompt_tokens_details/image_tokens")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0)
        .saturating_add(
            value
                .pointer("/prompt_tokens_details/video_tokens")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(0),
        );
    UsageCounters {
        prompt_tokens: u32_field("prompt_tokens"),
        completion_tokens: u32_field("completion_tokens"),
        total_tokens: u32_field("total_tokens"),
        cached_prompt_tokens: None,
        reasoning_tokens,
        vision_tokens,
        audio_tokens: value
            .pointer("/prompt_tokens_details/audio_tokens")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0),
    }
}

async fn wait_cancelled(external: &CancellationToken, internal: &CancellationToken) {
    loop {
        if external.is_cancelled() || internal.is_cancelled() {
            return;
        }
        tokio::time::sleep(REQUEST_POLL_INTERVAL).await;
    }
}

fn run_async<T, F, Fut>(operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T>> + 'static,
{
    thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| backend_error(format!("building HTTP runtime failed: {error}")))?
            .block_on(operation())
    })
    .join()
    .map_err(|_| backend_error("HTTP runtime worker panicked"))?
}

fn safe_identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
}

fn safe_metric_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b':' | b'.'))
}

fn bounded_error_text(value: &str) -> String {
    value.chars().take(512).collect()
}

fn map_http_error(error: reqwest::Error) -> EngineError {
    backend_error(error.to_string())
}

fn backend_error(message: impl Into<String>) -> EngineError {
    EngineError::OpenAiCompatible(message.into())
}

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::InvalidConfig(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    fn runtime() -> OpenAiCompatibleRuntimeBinding {
        OpenAiCompatibleRuntimeBinding {
            schema_version: 1,
            lifecycle: OpenAiCompatibleLifecycle::ManagedOrVerifiedAttach,
            runtime_id: "runtime".to_owned(),
            runtime_version: "1.0.0".to_owned(),
            runtime_revision: "ab".repeat(20),
            implementation: "engine".to_owned(),
            implementation_version: "1.0.0+rev".to_owned(),
            container_image_digest: format!("sha256:{}", "cd".repeat(32)),
            served_model: "org/model".to_owned(),
            native_context: 262_144,
            served_context: 524_288,
            max_concurrent: 2,
            calibrated_peak_gpu_memory_bytes: None,
            calibrated_peak_host_memory_bytes: None,
            memory_measurement_source: None,
            model_snapshot_file_count: 419,
            snapshot_manifest_sidecar: "snapshot_manifest".to_owned(),
            snapshot_manifest_sha256: "de".repeat(32),
            runtime_recipe_sidecar: "runtime_recipe".to_owned(),
            runtime_recipe_sha256: "ef".repeat(32),
            capabilities: BTreeSet::from(["streaming".to_owned()]),
            server_info_checks: BTreeMap::from([("/version".to_owned(), json!("1.0"))]),
            preflight: OpenAiCompatiblePreflightProfile {
                non_reasoning_chat_template_kwargs: BTreeMap::from([(
                    "enable_thinking".to_owned(),
                    json!(false),
                )]),
                reasoning_chat_template_kwargs: BTreeMap::from([(
                    "enable_thinking".to_owned(),
                    json!(true),
                )]),
                streaming_max_tokens: 32,
                tools_max_tokens: 384,
                json_max_tokens: 256,
                reasoning_max_tokens: 1024,
                cache_max_tokens: 32,
                cancellation_max_tokens: 4096,
                concurrency_max_tokens: 4096,
                cancellation_idle_metrics: BTreeSet::from([
                    "runtime_active_requests".to_owned(),
                    "runtime_queued_requests".to_owned(),
                ]),
                concurrency_active_metric: "runtime_active_requests".to_owned(),
            },
            prefix_cache_metric: None,
        }
    }

    #[test]
    fn endpoint_accepts_only_bare_loopback_http_origins() {
        assert!(validate_loopback_base_url("http://127.0.0.1:8000/").is_ok());
        assert!(validate_loopback_base_url("http://[::1]:8000/").is_ok());
        for rejected in [
            "https://127.0.0.1:8000/",
            "http://localhost:8000/",
            "http://192.0.2.1:8000/",
            "http://127.0.0.1:8000/v1",
            "http://user@127.0.0.1:8000/",
            "http://127.0.0.1/",
        ] {
            assert!(
                validate_loopback_base_url(rejected).is_err(),
                "accepted {rejected}"
            );
        }
    }

    #[test]
    fn signed_binding_validates_identity_and_capability_invariants() {
        runtime().validate().unwrap();
        let mut binding = runtime();
        binding.max_concurrent = 0;
        assert!(binding.validate().is_err());
        let mut binding = runtime();
        binding.capabilities.insert("prefix_cache".to_owned());
        assert!(binding.validate().is_err());
        let mut binding = runtime();
        binding.container_image_digest = "latest".to_owned();
        assert!(binding.validate().is_err());
        let mut binding = runtime();
        binding.preflight.concurrency_active_metric.clear();
        assert!(binding.validate().is_err());
    }

    #[test]
    fn initialized_kv_cache_comes_from_consistent_engine_metrics() {
        let sample =
            r#"vllm:cache_config_info{cache_dtype="fp8",ignored="one,two",engine="0"} 1.0"#;
        assert_eq!(vllm_cache_dtype(sample).unwrap(), "fp8");
        assert!(vllm_cache_dtype(&format!("{sample}\n{}", sample.replace("fp8", "auto"))).is_err());
        assert!(vllm_cache_dtype(&sample.replace("1.0", "0.0")).is_err());
        assert!(vllm_cache_dtype(&sample.replace("cache_dtype", "mamba_cache_dtype")).is_err());
    }

    #[test]
    fn vllm_binds_the_same_assistant_reasoning_alias_for_chat_and_tokenize() {
        let mut request = GenerateRequest::new("unused");
        request.messages =
            vec![json!({"role":"assistant","content":null,"reasoning_content":"I will check."})];
        let counts = vllm_chat_tokenize_body("model", &request).unwrap();
        normalize_vllm_reasoning_history(&mut request.messages).unwrap();
        let generate = chat_request_body("model", request).unwrap();
        assert_eq!(counts["messages"], generate["messages"]);
        assert_eq!(generate["messages"][0]["reasoning"], "I will check.");
        assert!(generate["messages"][0].get("reasoning_content").is_none());
        let mut conflict = [json!({"role":"assistant","reasoning":"a","reasoning_content":"b"})];
        assert!(normalize_vllm_reasoning_history(&mut conflict).is_err());
    }

    #[test]
    fn vllm_tokenizer_receives_generation_renderer_inputs() {
        let mut request = GenerateRequest::new("unused");
        request.messages = vec![json!({"role":"user","content":"look up a marker"})];
        request.grammar = Some(GrammarSpec::ToolCall {
            tools: vec![ToolSpec::new("lookup", json!({"type":"object"}))],
        });
        request
            .speciality_parameters
            .push(crate::GenerateSpecialityParameter {
                name: "reasoning_effort".into(),
                level: "high".into(),
                max_reasoning_tokens: None,
                target: crate::GenerateSpecialityTarget::ChatTemplateKwarg,
                native_path: "reasoning_effort".to_owned(),
                value: json!("high"),
            });
        let generation = chat_request_body("org/qwen4", request.clone()).unwrap();
        let tokenizer = vllm_chat_tokenize_body("org/qwen4", &request).unwrap();
        for field in ["model", "messages", "tools", "chat_template_kwargs"] {
            assert_eq!(tokenizer[field], generation[field]);
            assert!(!tokenizer[field].is_null());
        }
        for field in [
            "stream",
            "stream_options",
            "max_tokens",
            "temperature",
            "prompt",
        ] {
            assert!(tokenizer.get(field).is_none());
        }
    }

    #[test]
    fn deepseek_signed_effort_levels_map_to_native_template_kwargs() {
        let surface: Value = serde_json::from_str(include_str!(
            "../../../catalog/drafts/deepseek-v4.1-flash-1017-iq2-xxs/model-surface.json"
        ))
        .unwrap();
        let descriptor: mayhem_proto::ModelSpecialityDescriptor =
            serde_json::from_value(surface["adapter"]["specialities"][0].clone()).unwrap();
        let cases = [
            ("off", json!({"enable_thinking": false})),
            (
                "low",
                json!({"enable_thinking": true, "reasoning_effort": 50}),
            ),
            (
                "high",
                json!({"enable_thinking": true, "reasoning_effort": 75}),
            ),
            (
                "max",
                json!({"enable_thinking": true, "reasoning_effort": 100}),
            ),
        ];
        assert_eq!(descriptor.levels.len(), cases.len());
        assert_eq!(descriptor.default_level, "high");

        for endpoint in surface["adapter"]["endpoint_families"].as_array().unwrap() {
            let contract: mayhem_proto::EndpointFamilyContract =
                serde_json::from_value(endpoint.clone()).unwrap();
            let mapping = &contract.speciality_mappings["reasoning_effort"];
            assert_eq!(
                mapping.target,
                mayhem_proto::EndpointSpecialityTarget::ChatTemplateKwarg
            );
            let spec = &contract.request_attribute_specs[&mapping.request_path];
            assert_eq!(spec.default, None);
            let default = mayhem_proto::endpoint_speciality_level_for_request(
                &descriptor,
                mapping,
                None,
            )
            .unwrap();
            let request = preflight_request(
                "Hello",
                8,
                &BTreeMap::from([(mapping.native_path.clone(), default.native_value.clone())]),
            );
            let body = chat_request_body(DEEPSEEK_V41_MODEL_ID, request).unwrap();
            assert_eq!(body["chat_template_kwargs"], cases[2].1);
            for (name, expected) in &cases {
                let submitted = json!(name);
                mayhem_proto::validate_endpoint_attribute_value(spec, &submitted).unwrap();
                let level = mayhem_proto::endpoint_speciality_level_for_request(
                    &descriptor,
                    mapping,
                    Some(&submitted),
                )
                .unwrap();
                let request = preflight_request(
                    "Hello",
                    8,
                    &BTreeMap::from([(mapping.native_path.clone(), level.native_value.clone())]),
                );
                let body = chat_request_body(DEEPSEEK_V41_MODEL_ID, request).unwrap();
                assert_eq!(&body["chat_template_kwargs"], expected);
                assert!(body.get("reasoning_effort").is_none());
            }
        }
    }

    #[test]
    fn deepseek_native_effort_accepts_only_the_integer_range_and_published_aliases() {
        let render = |kwargs| {
            chat_request_body(
                DEEPSEEK_V41_MODEL_ID,
                preflight_request("Hello", 8, &kwargs),
            )
        };
        for effort in 1..=100 {
            let body = render(BTreeMap::from([(
                "reasoning_effort".to_owned(),
                json!(effort),
            )]))
            .unwrap();
            assert_eq!(
                body["chat_template_kwargs"],
                json!({"enable_thinking": true, "reasoning_effort": effort})
            );
        }
        for invalid in [
            json!(-1),
            json!(0),
            json!(101),
            json!(1.5),
            json!(true),
            json!("xhigh"),
            json!("medium"),
            json!("75"),
            json!(null),
        ] {
            assert!(render(BTreeMap::from([("reasoning_effort".to_owned(), invalid)])).is_err());
        }
        for enabled in [false, true] {
            let body = render(BTreeMap::from([(
                "enable_thinking".to_owned(),
                json!(enabled),
            )]))
            .unwrap();
            assert_eq!(
                body["chat_template_kwargs"],
                json!({"enable_thinking": enabled})
            );
        }
        let body = render(BTreeMap::from([
            ("enable_thinking".to_owned(), json!(false)),
            ("reasoning_effort".to_owned(), json!(54)),
        ]))
        .unwrap();
        assert_eq!(
            body["chat_template_kwargs"],
            json!({"enable_thinking": false, "reasoning_effort": 54})
        );
        for kwargs in [
            BTreeMap::from([("enable_thinking".to_owned(), json!("true"))]),
            BTreeMap::from([
                ("enable_thinking".to_owned(), json!(true)),
                ("reasoning_effort".to_owned(), json!("off")),
            ]),
        ] {
            assert!(render(kwargs).is_err());
        }
    }

    #[test]
    fn llama_server_requires_owned_engine_and_per_slot_context_proof() {
        let mut binding = runtime();
        binding.implementation = "llama.cpp".into();
        binding.implementation_version = "b13146-ade310008".into();
        binding.native_context = 1_048_576;
        binding.served_context = 262_144;
        binding.max_concurrent = 1;
        binding.server_info_checks = BTreeMap::from([
            ("/build_info".into(), json!(binding.implementation_version)),
            ("/total_slots".into(), json!(1)),
            ("/default_generation_settings/n_ctx".into(), json!(262_144)),
        ]);
        assert!(!binding.allows_verified_attach());
        binding.validate().unwrap();
        for field in [
            "/build_info",
            "/total_slots",
            "/default_generation_settings/n_ctx",
        ] {
            let mut changed = binding.clone();
            changed.server_info_checks.remove(field);
            assert!(changed.validate().is_err());
        }
        binding.served_context = 1_048_577;
        binding.server_info_checks.insert(
            "/default_generation_settings/n_ctx".into(),
            json!(binding.served_context),
        );
        assert!(binding.validate().is_err());
    }

    #[test]
    fn infernix_rendering_keeps_chat_history_tools_and_thinking_consistent() {
        let binding: OpenAiCompatibleRuntimeBinding = serde_json::from_slice(include_bytes!(
            "../../../catalog/drafts/qwen4-35b-a3b-infernix/runtime-binding.bootstrap.json"
        )).unwrap();
        binding.validate().unwrap();
        assert!(!binding.allows_verified_attach());
        for control in ["/slots", "/model", "/version", "/context", "/kv_tokens", "/prefix_cache"] {
            let mut other = binding.clone();
            other.server_info_checks.remove(control);
            assert!(other.validate().is_err(), "{control}");
        }
        let mut request = GenerateRequest::new("unused");
        request.messages = vec![
            json!({"role":"user","content":"look up a marker"}),
            json!({"role":"assistant","content":null,"reasoning_content":"checking",
                "tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]}),
            json!({"role":"tool","tool_call_id":"call_1","content":"ready"}),
        ];
        request.grammar = Some(GrammarSpec::ToolCall {
            tools: vec![ToolSpec::new("lookup", json!({"type":"object"}))],
        });
        request.speciality_parameters.push(crate::GenerateSpecialityParameter {
            name: "reasoning_effort".into(),
            level: "off".into(),
            max_reasoning_tokens: None,
            target: crate::GenerateSpecialityTarget::ChatTemplateKwarg,
            native_path: "reasoning_effort".into(),
            value: json!("off"),
        });
        let body = generation_request_body(&binding, request.clone()).unwrap();
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        assert!(body.pointer("/chat_template_kwargs/reasoning_effort").is_none());
        for level in ["low", "high", "xhigh"] {
            let mut on = request.clone();
            on.speciality_parameters.last_mut().unwrap().value = json!(level);
            let enabled = generation_request_body(&binding, on).unwrap();
            assert_eq!(enabled["chat_template_kwargs"]["reasoning_effort"], level);
        }
        let mut conflict = request.clone();
        let mut flag = conflict.speciality_parameters.last().unwrap().clone();
        flag.native_path = "enable_thinking".into();
        flag.value = json!(true);
        conflict.speciality_parameters.push(flag);
        assert!(generation_request_body(&binding, conflict).is_err());
        assert_eq!(body["messages"][1]["reasoning"], "checking");
        assert_eq!(body["messages"][2]["tool_call_id"], "call_1");
        assert_eq!(body["tools"][0]["function"]["name"], "lookup");
        assert_eq!(body["stream_options"]["include_usage"], true);
        let mut vllm = binding.clone();
        vllm.implementation = "vllm".into();
        vllm.served_model = mayhem_proto::QWEN4_NATIVE_MODEL_ID.into();
        let other = generation_request_body(&vllm, request).unwrap();
        assert_eq!(other["chat_template_kwargs"]["reasoning_effort"], "off");
    }

    #[test]
    fn vllm_requires_owned_engine_and_exact_build() {
        let mut binding = runtime();
        binding.implementation = "vllm".into();
        binding.native_context = 1_048_576;
        binding.served_context = 262_144;
        assert!(binding.validate().is_err());
        assert!(!binding.allows_verified_attach());
        assert!(runtime().allows_verified_attach());
        binding
            .server_info_checks
            .insert("/version".into(), json!(binding.implementation_version));
        binding.validate().unwrap();
    }

    #[test]
    fn request_maps_native_tools_json_and_reasoning_controls() {
        let mut request = GenerateRequest::new("hello");
        request.grammar = Some(GrammarSpec::ToolCall {
            tools: vec![ToolSpec::new("lookup", json!({"type": "object"}))],
        });
        request
            .speciality_parameters
            .push(crate::GenerateSpecialityParameter {
                name: "reasoning".to_owned(),
                level: "high".to_owned(),
                target: GenerateSpecialityTarget::ChatTemplateKwarg,
                native_path: "enable_thinking".to_owned(),
                value: json!(true),
                max_reasoning_tokens: None,
            });
        let body = chat_request_body("org/model", request).unwrap();
        assert_eq!(body["model"], "org/model");
        assert_eq!(body["tool_choice"], "required");
        assert_eq!(body["tools"][0]["function"]["name"], "lookup");
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
    }

    #[test]
    fn request_normalizes_hf_video_inside_mixed_chat_content() {
        let mut request = GenerateRequest::new("unused");
        request.messages = vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "Compare the inputs."},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,aW1hZ2U="}},
                {"type": "video", "video": {
                    "data": "dmlkZW8=",
                    "content_type": "video/mp4",
                    "num_frames": 8,
                    "fps": 2
                }},
                {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}
            ]
        })];

        let body = chat_request_body("org/model", request).unwrap();
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(
            content[0],
            json!({"type": "text", "text": "Compare the inputs."})
        );
        assert_eq!(
            content[1],
            json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,aW1hZ2U="}})
        );
        assert_eq!(
            content[2],
            json!({"type": "video_url", "video_url": {"url": "data:video/mp4;base64,dmlkZW8="}})
        );
        assert_eq!(
            content[3],
            json!({"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}})
        );
    }

    #[test]
    fn request_rejects_ambiguous_or_unsafe_hf_video_descriptors() {
        for video in [
            json!({"data": "dmlkZW8=", "url": "https://example.test/video.mp4", "content_type": "video/mp4"}),
            json!({"data": "dmlkZW8=", "content_type": "text/plain"}),
            json!({"frames": ["ZnJhbWU="]}),
        ] {
            let mut request = GenerateRequest::new("unused");
            request.messages = vec![json!({
                "role": "user",
                "content": [{"type": "video", "video": video}]
            })];
            assert!(chat_request_body("org/model", request).is_err(), "{video}");
        }
    }

    #[test]
    fn qwen4_video_uses_the_same_runtime_sampling_for_generation_and_counting() {
        use mayhem_proto::QWEN4_NATIVE_MODEL_ID;

        let canary: Value = serde_json::from_str(include_str!(
            "../../../catalog/canaries/canary-qwen4-35b-a3b-uncensored-nvfp4-v1.json"
        ))
        .unwrap();
        let video = canary["prompts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|prompt| prompt["id"] == "qwen4-video-understanding")
            .unwrap()["messages"][0]["content"][1]["video"]
            .clone();
        let source = video["data"].as_str().unwrap();
        let mut request = GenerateRequest::new("unused");
        request.messages = vec![json!({"role":"user","content":[{"type":"video","video":video}]})];
        let generation = chat_request_body(QWEN4_NATIVE_MODEL_ID, request.clone()).unwrap();
        let tokenization = vllm_chat_tokenize_body(QWEN4_NATIVE_MODEL_ID, &request).unwrap();
        assert_eq!(generation["messages"], tokenization["messages"]);
        assert_eq!(generation["messages"][0]["content"][0], json!({
            "type":"video_url","video_url":{"url":format!("data:video/mp4;base64,{source}")}
        }));
        for body in [generation, tokenization] {
            assert!(body.get("media_io_kwargs").is_none());
            assert!(body.get("mm_processor_kwargs").is_none());
        }

        for (field, value) in [("fps", json!(1.0)), ("fps", json!(8.0)), ("num_frames", json!(4)), ("num_frames", json!(12))] {
            request.messages[0]["content"][0]["video"][field] = value;
            let generation_error = chat_request_body(QWEN4_NATIVE_MODEL_ID, request.clone())
                .unwrap_err().to_string();
            let tokenization_error = vllm_chat_tokenize_body(QWEN4_NATIVE_MODEL_ID, &request)
                .unwrap_err().to_string();
            assert_eq!(generation_error, tokenization_error);
            assert!(generation_error.contains("does not accept video.fps or video.num_frames"));
            request.messages[0]["content"][0]["video"].as_object_mut().unwrap().remove(field);
        }
    }

    #[test]
    fn qwen4_video_catalog_accepts_inline_data_and_rejects_sampling_overrides() {
        let surface: Value = serde_json::from_str(include_str!(
            "../../../catalog/drafts/qwen4-35b-a3b-uncensored/model-surface.json"
        ))
        .unwrap();
        let contract = surface["adapter"]["endpoint_families"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["family"] == mayhem_proto::ENDPOINT_HF_MULTIMODAL_CHAT)
            .unwrap();
        let contract = serde_json::from_value(contract.clone()).unwrap();
        let mut request = json!({"model":mayhem_proto::QWEN4_NATIVE_MODEL_ID,"messages":[{"role":"user","content":[{
            "type":"video","video":{"data":"dmlkZW8=","content_type":"video/mp4"}
        }]}]});
        mayhem_proto::validate_endpoint_request(&contract, &request).unwrap();
        for (field, value) in [("fps", 8), ("num_frames", 16)] {
            let video = request["messages"][0]["content"][0]["video"].as_object_mut().unwrap();
            video.insert(field.into(), json!(value));
            let errors = mayhem_proto::validate_endpoint_request(&contract, &request).unwrap_err();
            assert!(errors.iter().any(|err| err.path == format!("messages.content.video.{field}")));
            request["messages"][0]["content"][0]["video"].as_object_mut().unwrap().remove(field);
        }
    }

    #[test]
    fn canonical_canary_units_ignore_sse_segmentation_and_bind_content() {
        let fingerprint = |tokens: &[i32]| {
            let mut hasher = blake3::Hasher::new();
            for token in tokens {
                hasher.update(&token.to_be_bytes());
            }
            hasher.finalize().to_hex().to_string()
        };
        let collect = |deltas: &[Value]| {
            let (events, _receiver) = mpsc::channel();
            let mut collector = StreamCollector::default();
            for delta in deltas {
                collector.push(delta.clone(), &events).unwrap();
            }
            collector.finish(&events).unwrap().text
        };
        let split = collect(&[
            json!({"choices":[{"delta":{"reasoning_content":"inspect "}}]}),
            json!({"choices":[{"delta":{"reasoning_content":"alpha"}}]}),
            json!({"choices":[{"delta":{"content":"answer "}}]}),
            json!({"choices":[{"delta":{"content":"α"}}]}),
        ]);
        let joined = collect(&[
            json!({"choices":[{"delta":{"reasoning":"inspect alpha","reasoning_content":null}}]}),
            json!({"choices":[{"delta":{"content":"answer α"}}]}),
        ]);
        let different = collect(&[
            json!({"choices":[{"delta":{"reasoning_content":"inspect bravo"}}]}),
            json!({"choices":[{"delta":{"content":"answer β"}}]}),
        ]);
        let split_units = mayhem_proto::openai_compatible_canary_units(&split);
        let joined_units = mayhem_proto::openai_compatible_canary_units(&joined);
        let different_units = mayhem_proto::openai_compatible_canary_units(&different);

        assert_eq!(split, "<think>inspect alpha</think>answer α");
        assert_eq!(split, joined);
        assert_eq!(split_units, joined_units);
        assert_eq!(fingerprint(&split_units), fingerprint(&joined_units));
        assert_eq!(split_units.len(), different_units.len());
        assert_ne!(split_units, different_units);
        assert_ne!(fingerprint(&split_units), fingerprint(&different_units));
    }

    #[test]
    fn preflight_reasoning_controls_have_unique_safe_names() {
        let controls = BTreeMap::from([
            ("enable_thinking".to_owned(), json!(true)),
            ("preserve_thinking".to_owned(), json!(true)),
            ("reasoning_effort".to_owned(), json!("xhigh")),
        ]);
        let request = preflight_request("reason", 1024, &controls);

        request.validate_sampling().unwrap();
        assert_eq!(request.speciality_parameters.len(), 3);
        assert_eq!(
            request
                .speciality_parameters
                .iter()
                .map(|parameter| (parameter.name.as_str(), parameter.native_path.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("enable_thinking", "enable_thinking"),
                ("preserve_thinking", "preserve_thinking"),
                ("reasoning_effort", "reasoning_effort"),
            ]
        );
    }

    #[test]
    fn concurrency_proof_polls_past_a_delayed_active_metric_sample() {
        let (started_tx, started_rx) = mpsc::channel();
        started_tx.send(0).unwrap();
        started_tx.send(1).unwrap();
        let mut samples = [0.0, 0.0, 2.0].into_iter();
        let mut polls = 0;

        wait_for_concurrency_proof(
            2,
            &started_rx,
            Duration::from_secs(1),
            Duration::ZERO,
            || {
                polls += 1;
                Ok(samples.next().unwrap_or(2.0))
            },
        )
        .unwrap();

        assert_eq!(polls, 3);
    }

    #[test]
    fn prometheus_parser_sums_labeled_samples_exactly() {
        let metrics = "# HELP x cache\nsglang:cached_tokens_total{rank=\"0\"} 12\nsglang:cached_tokens_total{rank=\"1\"} 7\nsglang:cached_tokens_total_extra 90\n";
        assert_eq!(
            prometheus_metric_sum(metrics, "sglang:cached_tokens_total").unwrap(),
            19.0
        );
    }

    #[test]
    fn replay_cache_proof_requires_attributable_bounded_hits() {
        let usage = |input, cached| json!({"usage":{"prompt_tokens":input,"prompt_tokens_details":{"cached_tokens":cached}}});
        let first = usage(2048, 0);
        assert!(verify_replayed_usage(&first, &usage(2048, 2047)).is_ok());
        for miss in [usage(2048, 0), usage(2048, 2049), usage(2049, 2047), json!({})] {
            assert!(verify_replayed_usage(&first, &miss).is_err());
        }
    }

    #[test]
    fn prefix_cache_proof_accepts_lazy_zero_baseline_but_requires_replay_increase() {
        let metric = "sglang:cached_tokens_total";
        let absent = "# HELP sglang:num_running_reqs running\nsglang:num_running_reqs 0\n";
        let first_hit = "sglang:cached_tokens_total{rank=\"0\",source=\"gpu\"} 25472\n";

        verify_prefix_cache_metric_increase(metric, absent, first_hit).unwrap();
        assert!(verify_prefix_cache_metric_increase(metric, absent, absent).is_err());
        assert!(verify_prefix_cache_metric_increase(metric, first_hit, first_hit).is_err());
    }

    fn spawn_sse_server(chunks: Vec<Vec<u8>>, hold_open: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).unwrap();
                if read == 0 {
                    return;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
                )
                .unwrap();
            for chunk in chunks {
                write!(socket, "{:x}\r\n", chunk.len()).unwrap();
                socket.write_all(&chunk).unwrap();
                socket.write_all(b"\r\n").unwrap();
                socket.flush().unwrap();
                thread::sleep(Duration::from_millis(2));
            }
            if hold_open {
                thread::sleep(Duration::from_secs(3));
            } else {
                socket.write_all(b"0\r\n\r\n").unwrap();
            }
        });
        format!("http://{address}/")
    }

    fn spawn_tool_recovery_server() -> (String, mpsc::Receiver<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (requests, observed) = mpsc::channel();
        thread::spawn(move || {
            let responses = [
                vec![
                    json!({"choices":[{"delta":{"reasoning_content":"I will call the tool.\n<tool_call><function=command><parameter=command>date</parameter></function></tool_call>"}}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
                    json!({"usage":{"prompt_tokens":100,"completion_tokens":24,"total_tokens":124,"reasoning_tokens":24}}),
                ],
                vec![
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_recovered","function":{"name":"command","arguments":"{\"command\":\"date\"}"}}]}}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                    json!({"usage":{"prompt_tokens":100,"completion_tokens":8,"total_tokens":108,"reasoning_tokens":0}}),
                ],
            ];
            for response in responses {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let header_end = loop {
                    let read = socket.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                    if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = std::str::from_utf8(&request[..header_end]).unwrap();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap();
                while request.len() < header_end + length {
                    let read = socket.read(&mut buffer).unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&buffer[..read]);
                }
                requests
                    .send(
                        serde_json::from_slice(&request[header_end..header_end + length]).unwrap(),
                    )
                    .unwrap();
                let mut payload = response
                    .into_iter()
                    .map(|chunk| format!("data: {chunk}\n\n"))
                    .collect::<String>();
                payload.push_str("data: [DONE]\n\n");
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    payload.len()
                )
                .unwrap();
                socket.write_all(payload.as_bytes()).unwrap();
            }
        });
        (format!("http://{address}/"), observed)
    }

    fn spawn_identity_server(responses: Vec<(&'static str, Value)>) -> String {
        spawn_identity_server_with_status(
            responses
                .into_iter()
                .map(|(path, body)| (path, 200, body))
                .collect(),
        )
    }

    fn spawn_identity_server_with_status(responses: Vec<(&'static str, u16, Value)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            for (expected_path, status, body) in responses {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = socket.read(&mut buffer).unwrap();
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let request = String::from_utf8(request).unwrap();
                assert!(
                    request.starts_with(&format!("GET {expected_path} HTTP/1.1\r\n")),
                    "unexpected request: {request}"
                );
                let body = serde_json::to_vec(&body).unwrap();
                write!(
                    socket,
                    "HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                socket.write_all(&body).unwrap();
            }
        });
        format!("http://{address}/")
    }

    fn finish_identity_probe(backend: &mut OpenAiCompatibleBackend) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut healthy = backend.component_healthy();
        while backend.identity_health.probe.is_some() {
            assert!(Instant::now() < deadline, "identity probe did not finish");
            thread::sleep(Duration::from_millis(1));
            healthy = backend.component_healthy();
        }
        healthy
    }

    fn identity_test_backend(base_url: String) -> OpenAiCompatibleBackend {
        let binding = runtime();
        let mut backend = OpenAiCompatibleBackend::new(OpenAiCompatibleBackendConfig {
            base_url: base_url.clone(),
            runtime: binding.clone(),
            readiness_timeout: Duration::ZERO,
        })
        .unwrap();
        backend.loaded = Some(Arc::new(LoadedBackend {
            client: Client::builder().build().unwrap(),
            base_url: validate_loopback_base_url(&base_url).unwrap(),
            runtime: binding,
            artifact: crate::ModelArtifact::openai_compatible_model("unused"),
            ctx_size: 1024,
            proven_capabilities: BTreeSet::new(),
            gate: Arc::new(GenerationGate {
                capacity: 2,
                active: Mutex::new(0),
                changed: Condvar::new(),
            }),
        }));
        backend
    }

    fn llama_tokenization_test_backend(
        exchanges: Vec<(&'static str, Value, Value)>,
    ) -> OpenAiCompatibleBackend {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/", listener.local_addr().unwrap());
        thread::spawn(move || {
            for (path, expected_body, response) in exchanges {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line, format!("POST /{path} HTTP/1.1\r\n"));
                let mut content_length = None;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        content_length = Some(length.trim().parse::<usize>().unwrap());
                    }
                }
                let mut body = vec![0; content_length.unwrap()];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap(),
                    expected_body
                );
                let response = response.to_string();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            }
        });
        llama_tokenization_backend(base_url)
    }

    fn llama_tokenization_backend(base_url: String) -> OpenAiCompatibleBackend {
        let mut backend = identity_test_backend(base_url);
        Arc::get_mut(backend.loaded.as_mut().unwrap())
            .unwrap()
            .runtime
            .implementation = "llama.cpp".into();
        backend
    }

    fn llama_image_request() -> GenerateRequest {
        let mut request = GenerateRequest::new("");
        request.messages = vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "Describe this"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}}
            ]
        })];
        request
    }

    #[test]
    fn llama_chat_count_posts_generation_body_once_and_counts_images() {
        let text = GenerateRequest::new("Hello");
        let image = llama_image_request();
        let path = "v1/chat/completions/input_tokens";
        let backend = llama_tokenization_test_backend(vec![
            (
                path,
                chat_request_body("org/model", text.clone()).unwrap(),
                json!({"object": "response.input_tokens", "input_tokens": 19}),
            ),
            (
                path,
                chat_request_body("org/model", image.clone()).unwrap(),
                json!({"object": "response.input_tokens", "input_tokens": 517}),
            ),
            (
                path,
                chat_request_body("org/model", text.clone()).unwrap(),
                json!({"input_tokens": -1}),
            ),
        ]);
        assert_eq!(backend.count_request_tokens(&text).unwrap(), 19);
        let concurrent = backend.concurrent_generation_backend().unwrap();
        assert_eq!(concurrent.count_request_tokens(&image).unwrap(), 517);
        assert!(backend
            .count_request_tokens(&text)
            .unwrap_err()
            .to_string()
            .contains("returned invalid input_tokens"));
    }

    #[test]
    fn llama_chat_rejects_multimodal_ids_before_contacting_runtime() {
        let backend = llama_tokenization_backend("http://127.0.0.1:1/".into());
        let concurrent = backend.concurrent_generation_backend().unwrap();
        let error = concurrent.tokenize_request(&llama_image_request()).unwrap_err();
        assert!(matches!(error, EngineError::InvalidRequest(detail)
            if detail.contains("does not expose token IDs for multimodal requests")));
    }

    #[test]
    fn llama_chat_ids_use_runtime_template_and_prompt_special_tokens() {
        let mut request = GenerateRequest::new("unused local rendering");
        request.messages = vec![
            json!({"role": "system", "content": "Answer briefly"}),
            json!({"role": "user", "content": [{"type": "text", "text": "Hello"}]}),
        ];
        request
            .speciality_parameters
            .push(crate::GenerateSpecialityParameter {
                name: "reasoning_effort".into(),
                level: "none".into(),
                target: GenerateSpecialityTarget::ChatTemplateKwarg,
                native_path: "enable_thinking".into(),
                value: json!(false),
                max_reasoning_tokens: None,
            });
        let prompt = "<｜begin▁of▁sentence｜>Answer briefly<｜User｜>Hello<｜Assistant｜>";
        let backend = llama_tokenization_test_backend(vec![
            (
                "apply-template",
                chat_request_body("org/model", request.clone()).unwrap(),
                json!({"prompt": prompt}),
            ),
            (
                "tokenize",
                json!({"content": prompt, "add_special": true, "parse_special": true}),
                json!({"tokens": [100, 203, 7]}),
            ),
            (
                "tokenize",
                json!({"content": "Hello", "add_special": false, "parse_special": true}),
                json!({"tokens": [203]}),
            ),
        ]);
        assert_eq!(
            backend.tokenize_request(&request).unwrap().token_ids,
            [100, 203, 7]
        );
        assert_eq!(backend.tokenize("Hello").unwrap().token_ids, [203]);
    }

    #[test]
    fn busy_scheduler_identity_unavailability_is_not_runtime_failure() {
        let models = json!({"data":[{"id":"org/model","max_model_len":524288}]});
        let base = spawn_identity_server_with_status(vec![
            ("/v1/models", 200, models.clone()),
            ("/server_info", 503, json!({})),
            ("/v1/models", 200, models.clone()),
            ("/server_info", 503, json!({})),
            ("/v1/models", 200, models),
            ("/server_info", 503, json!({})),
        ]);
        let mut backend = identity_test_backend(base);
        let gate = Arc::clone(&backend.loaded.as_ref().unwrap().gate);
        let permit = gate.acquire(&CancellationToken::new()).unwrap();
        backend.identity_health.first_unavailable_at =
            Some(Instant::now() - IDENTITY_UNAVAILABLE_GRACE);
        assert!(finish_identity_probe(&mut backend));
        assert!(backend.identity_health.first_unavailable_at.is_none());
        drop(permit);
        backend.identity_health.next_probe_at = None;
        assert!(finish_identity_probe(&mut backend));
        assert!(backend.identity_health.first_unavailable_at.is_some());
        backend.identity_health.first_unavailable_at =
            Some(Instant::now() - IDENTITY_UNAVAILABLE_GRACE);
        backend.identity_health.next_probe_at = None;
        assert!(!finish_identity_probe(&mut backend));
    }

    #[test]
    fn busy_runtime_identity_mismatch_still_retires_runtime() {
        let base = spawn_identity_server(vec![
            (
                "/v1/models",
                json!({"data":[{"id":"org/model","max_model_len":524288}]}),
            ),
            ("/server_info", json!({"version":"drifted"})),
        ]);
        let mut backend = identity_test_backend(base);
        let _permit = backend
            .loaded
            .as_ref()
            .unwrap()
            .gate
            .acquire(&CancellationToken::new())
            .unwrap();
        assert!(!finish_identity_probe(&mut backend));
    }

    #[test]
    fn busy_runtime_frontend_unavailability_still_retires_runtime() {
        let base = spawn_identity_server_with_status(vec![("/v1/models", 503, json!({}))]);
        let mut backend = identity_test_backend(base);
        let _permit = backend
            .loaded
            .as_ref()
            .unwrap()
            .gate
            .acquire(&CancellationToken::new())
            .unwrap();
        backend.identity_health.first_unavailable_at =
            Some(Instant::now() - IDENTITY_UNAVAILABLE_GRACE);
        assert!(!finish_identity_probe(&mut backend));
    }

    #[test]
    fn pending_identity_probe_does_not_block_or_multiply() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let (accepted_tx, accepted_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            accepted_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            // One probe request only, despite repeated provider-loop polls.
            listener.set_nonblocking(true).unwrap();
            assert!(
                matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
            );
            socket
                .write_all(b"HTTP/1.1 503 Busy\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}")
                .unwrap();
        });
        let mut backend = identity_test_backend(base);
        assert!(backend.component_healthy());
        accepted_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        for _ in 0..100 {
            assert!(backend.component_healthy());
        }
        assert!(backend.identity_health.probe.is_some());
        release_tx.send(()).unwrap();
        assert!(finish_identity_probe(&mut backend));
        server.join().unwrap();
    }

    #[test]
    fn component_health_rechecks_models_and_signed_server_identity() {
        let binding = runtime();
        let base_url = spawn_identity_server(vec![
            (
                "/v1/models",
                json!({"data":[{"id":"org/model","max_model_len":524288}]}),
            ),
            ("/server_info", json!({"version":"1.0"})),
            (
                "/v1/models",
                json!({"data":[{"id":"org/model","max_model_len":524288}]}),
            ),
            ("/server_info", json!({"version":"drifted"})),
        ]);
        let mut backend = OpenAiCompatibleBackend::new(OpenAiCompatibleBackendConfig {
            base_url: base_url.clone(),
            runtime: binding.clone(),
            readiness_timeout: Duration::ZERO,
        })
        .unwrap();
        backend.loaded = Some(Arc::new(LoadedBackend {
            client: Client::builder().build().unwrap(),
            base_url: validate_loopback_base_url(&base_url).unwrap(),
            runtime: binding,
            artifact: crate::ModelArtifact::openai_compatible_model("unused"),
            ctx_size: 1024,
            proven_capabilities: BTreeSet::from(["streaming".to_owned()]),
            gate: Arc::new(GenerationGate {
                capacity: 2,
                active: Mutex::new(0),
                changed: Condvar::new(),
            }),
        }));
        assert!(finish_identity_probe(&mut backend));
        backend.identity_health.next_probe_at = None;
        assert!(!finish_identity_probe(&mut backend));
    }

    #[test]
    fn transient_identity_failure_does_not_retire_live_runtime() {
        let binding = runtime();
        let base_url = spawn_identity_server_with_status(vec![
            ("/v1/models", 503, json!({})),
            (
                "/v1/models",
                200,
                json!({"data":[{"id":"org/model","max_model_len":524288}]}),
            ),
            ("/server_info", 200, json!({"version":"1.0"})),
        ]);
        let mut backend = OpenAiCompatibleBackend::new(OpenAiCompatibleBackendConfig {
            base_url: base_url.clone(),
            runtime: binding.clone(),
            readiness_timeout: Duration::ZERO,
        })
        .unwrap();
        backend.loaded = Some(Arc::new(LoadedBackend {
            client: Client::builder().build().unwrap(),
            base_url: validate_loopback_base_url(&base_url).unwrap(),
            runtime: binding,
            artifact: crate::ModelArtifact::openai_compatible_model("unused"),
            ctx_size: 1024,
            proven_capabilities: BTreeSet::new(),
            gate: Arc::new(GenerationGate {
                capacity: 2,
                active: Mutex::new(0),
                changed: Condvar::new(),
            }),
        }));
        assert!(finish_identity_probe(&mut backend));
        assert!(backend.component_healthy()); // cached during retry interval
        assert!(backend.identity_health.first_unavailable_at.is_some());
        backend.identity_health.next_probe_at = None;
        assert!(finish_identity_probe(&mut backend));
        assert!(backend.identity_health.first_unavailable_at.is_none());
    }

    #[test]
    fn sustained_identity_failure_retires_runtime_after_grace() {
        let binding = runtime();
        let base_url = spawn_identity_server_with_status(vec![
            ("/v1/models", 503, json!({})),
            ("/v1/models", 503, json!({})),
        ]);
        let mut backend = OpenAiCompatibleBackend::new(OpenAiCompatibleBackendConfig {
            base_url: base_url.clone(),
            runtime: binding.clone(),
            readiness_timeout: Duration::ZERO,
        })
        .unwrap();
        backend.loaded = Some(Arc::new(LoadedBackend {
            client: Client::builder().build().unwrap(),
            base_url: validate_loopback_base_url(&base_url).unwrap(),
            runtime: binding,
            artifact: crate::ModelArtifact::openai_compatible_model("unused"),
            ctx_size: 1024,
            proven_capabilities: BTreeSet::new(),
            gate: Arc::new(GenerationGate {
                capacity: 2,
                active: Mutex::new(0),
                changed: Condvar::new(),
            }),
        }));
        assert!(finish_identity_probe(&mut backend));
        backend.identity_health.first_unavailable_at =
            Some(Instant::now() - IDENTITY_UNAVAILABLE_GRACE - Duration::from_secs(1));
        backend.identity_health.next_probe_at = None;
        assert!(!finish_identity_probe(&mut backend));
        assert!(!backend.component_healthy()); // remains failed until recovery or restart
    }

    #[test]
    fn deepseek_sse_reports_exact_prefill_and_generated_usage() {
        let mut collector = StreamCollector {
            native_usage: Some(deepseek_usage::StreamUsage::new(32)),
            ..StreamCollector::default()
        };
        let (sender, receiver) = mpsc::channel();
        let role = json!([{"index":0,"delta":{"role":"assistant","content":null}}]);
        let progress = |processed, evaluated| {
            json!({
                "choices": role,
                "prompt_progress": {"total":2409,"cache":2405,"processed":processed,"time_ms":3},
                "timings": {"cache_n":2405,"prompt_n":evaluated,"predicted_n":0},
                "usage": null,
            })
        };
        let frames = [
            progress(2405, 0),
            progress(2409, 2), // The prompt cursor is ahead of actual evaluation.
            progress(2409, 4),
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"réflexion"}}],
                "timings":{"cache_n":2405,"prompt_n":4,"predicted_n":5}}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call-1",
                "function":{"name":"check_status","arguments":"{\"unit\":"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,
                "function":{"arguments":"\"blue\"}"}}]}}],
                "timings":{"cache_n":2405,"prompt_n":4,"predicted_n":11}}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":2409,"completion_tokens":13,"total_tokens":2422,
                "prompt_tokens_details":{"cached_tokens":2405}},
                "timings":{"cache_n":2405,"prompt_n":4,"predicted_n":13}}),
        ];
        let stream = frames
            .iter()
            .map(|frame| format!("data: {frame}\r\n\r\n"))
            .collect::<String>()
            + "data: [DONE]\r\n\r\n";
        let mut pending = Vec::new();
        let mut done = false;
        // Single-byte fragments split both SSE framing and multibyte reasoning.
        for byte in stream.bytes() {
            if push_sse_bytes(&mut pending, &[byte], &mut collector, &sender).unwrap() {
                done = true;
                break;
            }
        }
        assert!(done);
        let output = collector.finish(&sender).unwrap();
        assert!(output.text.contains("réflexion"));
        assert!(output.text.contains("check_status"));
        assert_eq!(output.usage.cached_prompt_tokens, Some(2405));
        assert_eq!(output.usage.completion_tokens, 13);
        assert_eq!(output.usage.total_tokens, 2422);
        assert_eq!(output.usage.reasoning_tokens, 0);

        assert!(matches!(
            receiver.try_recv().unwrap(),
            StreamEvent::Usage {
                counters: UsageCounters {
                    prompt_tokens: 2409,
                    cached_prompt_tokens: Some(2405),
                    completion_tokens: 0,
                    ..
                },
                final_usage: false,
            }
        ));
        let snapshots: Vec<_> = receiver
            .try_iter()
            .filter_map(|event| match event {
                StreamEvent::Usage {
                    counters,
                    final_usage,
                } => Some((counters.completion_tokens, final_usage)),
                _ => None,
            })
            .collect();
        assert_eq!(snapshots, [(5, false), (11, false), (13, true)]);
    }

    #[test]
    fn deepseek_generation_requests_enable_native_measures_on_the_pinned_runtime() {
        check_deepseek_generation_requests_enable_native_measures_on_the_pinned_runtime(DEEPSEEK_V41_MODEL_ID);
        check_deepseek_generation_requests_enable_native_measures_on_the_pinned_runtime(mayhem_proto::DEEPSEEK_V41_1214_NATIVE_MODEL_ID);
    }

    fn check_deepseek_generation_requests_enable_native_measures_on_the_pinned_runtime(model_id: &str) {
        let mut runtime = runtime();
        let request = GenerateRequest::new("cached request").with_max_new_tokens(32);
        let ordinary = generation_request_body(&runtime, request.clone()).unwrap();
        assert!(ordinary.get("return_progress").is_none());
        assert!(ordinary.get("timings_per_token").is_none());

        runtime.served_model = model_id.to_owned();
        runtime.implementation = "llama.cpp".to_owned();
        runtime.runtime_id = DEEPSEEK_RUNTIME_ID.to_owned();
        assert!(generation_request_body(&runtime, request.clone()).is_err());
        runtime.runtime_revision = DEEPSEEK_RUNTIME_REVISION.to_owned();
        let body = generation_request_body(&runtime, request).unwrap();
        assert_eq!(body["return_progress"], true);
        assert_eq!(body["timings_per_token"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["max_tokens"], 32);
    }

    #[test]
    fn deepseek_sse_without_final_usage_cannot_complete() {
        let mut collector = StreamCollector {
            native_usage: Some(deepseek_usage::StreamUsage::new(32)),
            ..StreamCollector::default()
        };
        let (sender, receiver) = mpsc::channel();
        let mut pending = Vec::new();
        assert!(push_sse_bytes(
            &mut pending,
            b"data: {\"choices\":[],\"usage\":null}\n\ndata: [DONE]\n\n",
            &mut collector,
            &sender,
        )
        .unwrap());
        assert!(collector.finish(&sender).is_err());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn deepseek_sse_rejects_zero_generated_tokens_after_output() {
        let mut collector = StreamCollector {
            native_usage: Some(deepseek_usage::StreamUsage::new(32)),
            ..StreamCollector::default()
        };
        let (sender, receiver) = mpsc::channel();
        collector
            .push(
                json!({"choices":[{"index":0,"delta":{"content":"hi"}}]}),
                &sender,
            )
            .unwrap();
        assert!(collector
            .push(
                json!({"choices":[],"usage":{
                    "prompt_tokens":2409,"completion_tokens":0,"total_tokens":2409,
                    "prompt_tokens_details":{"cached_tokens":2405},
                }}),
                &sender
            )
            .is_err());
        assert!(!receiver
            .try_iter()
            .any(|event| matches!(event, StreamEvent::Usage { .. })));
    }

    #[test]
    fn infernix_repetition_rejects_partial_output_without_retry() {
        let (tx, rx) = mpsc::channel();
        let mut collector = StreamCollector::default();
        collector.push(json!({"choices":[{"delta":{"content":"draft"}}]}), &tx).unwrap();
        let error = collector.push(json!({"choices":[{
            "finish_reason":"content_repetition",
            "delta":{"tool_calls":[{"index":0,"function":{"name":"write","arguments":"{}"}}]}
        }]}), &tx).unwrap_err();
        assert!(matches!(error, EngineError::OutputRepetition));
        assert!(collector.finish_reason.is_none());
        assert_eq!(rx.try_iter().count(), 1);
        for (reason, expected) in [("stop", FinishReason::Stop), ("length", FinishReason::Length)] {
            let mut normal = StreamCollector::default();
            normal.push(json!({"choices":[{"delta":{},"finish_reason":reason}]}), &tx).unwrap();
            assert_eq!(normal.finish_reason, Some(expected));
        }
    }

    #[test]
    fn infernix_orphaned_tool_tail_is_never_an_answer() {
        let binding: OpenAiCompatibleRuntimeBinding = serde_json::from_slice(include_bytes!(
            "../../../catalog/drafts/qwen4-35b-a3b-infernix/runtime-binding.bootstrap.json"
        ))
        .unwrap();
        let mut request = GenerateRequest::new("Update the file.");
        request.tools = vec![json!({"type":"function",
            "function":{"name":"write_file","parameters":{"type":"object"}}})];
        let body = generation_request_body(&binding, request).unwrap();
        let mut lines = vec![];
        let mut contents = vec!["I will update the file.\n"];
        let tail = "</parameter> <parameter=path> report.js </parameter> </function> </tool_call>";
        contents.extend((0..tail.len()).map(|i| &tail[i..i + 1]));
        for content in contents {
            let frame = json!({"choices":[{"delta":{"content":content}}]});
            lines.push(format!("data: {frame}\n\n").into_bytes());
        }
        lines.push(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                .to_vec(),
        );
        let base = spawn_sse_server(lines, false);
        let client = Client::builder().build().unwrap();
        let url = Url::parse(&format!("{base}v1/chat/completions")).unwrap();
        let (tx, rx) = mpsc::channel();
        let result = run_async(move || async move {
            let policy = StreamPolicy {
                guard_infernix_tools: infernix_tool_text::enabled(&binding.implementation, &body),
                ..StreamPolicy::default()
            };
            stream_completion(
                client,
                url,
                body,
                policy,
                CancellationToken::new(),
                CancellationToken::new(),
                tx,
            )
            .await
        });
        let mut visible = String::new();
        for event in rx {
            match event {
                StreamEvent::Text {
                    kind: StreamTextKind::Content,
                    text,
                } => visible.push_str(&text),
                StreamEvent::Complete(_) => panic!("a broken tool call completed as an answer"),
                _ => panic!("unexpected event for plain content"),
            }
        }
        assert_eq!(visible, "I will update the file.\n");
        assert!(matches!(result, Err(EngineError::InvalidOutput(_))));
    }

    #[test]
    fn actual_http_stream_retains_split_utf8_and_sse_boundaries() {
        let line = "data: {\"choices\":[{\"delta\":{\"content\":\"Grüße\"}}]}\n\n";
        let bytes = line.as_bytes();
        let split = bytes
            .windows(2)
            .position(|window| window == "ü".as_bytes())
            .unwrap()
            + 1;
        let base = spawn_sse_server(
            vec![
                bytes[..split].to_vec(),
                bytes[split..].to_vec(),
                b"data: [DONE]\n\n".to_vec(),
            ],
            false,
        );
        let client = Client::builder().build().unwrap();
        let url = Url::parse(&format!("{base}v1/chat/completions")).unwrap();
        let (tx, rx) = mpsc::channel();
        run_async(move || async move {
            stream_completion(
                client,
                url,
                json!({}),
                StreamPolicy::default(),
                CancellationToken::new(),
                CancellationToken::new(),
                tx,
            )
            .await
        })
        .unwrap();
        let mut text = String::new();
        let mut complete = None;
        for event in rx {
            match event {
                StreamEvent::Text { text: part, .. } => text.push_str(&part),
                StreamEvent::Complete(output) => complete = Some(output),
                StreamEvent::Usage { .. } => panic!("unexpected native usage event"),
                StreamEvent::Error(error) => panic!("unexpected stream error: {error}"),
            }
        }
        assert_eq!(text, "Grüße");
        assert_eq!(complete.unwrap().text, "Grüße");
    }

    #[test]
    fn complete_tool_markup_in_reasoning_retries_as_structured_call() {
        let (base, requests) = spawn_tool_recovery_server();
        let client = Client::builder().build().unwrap();
        let url = Url::parse(&format!("{base}v1/chat/completions")).unwrap();
        let (tx, rx) = mpsc::channel();
        run_async(move || async move {
            stream_completion(
                client,
                url,
                json!({
                    "model":"org/model",
                    "max_tokens":256,
                    "tools":[{"type":"function","function":{"name":"command","parameters":{"type":"object"}}}],
                    "tool_choice":"auto",
                    "chat_template_kwargs":{"enable_thinking":true}
                }),
                StreamPolicy {
                    non_reasoning_kwargs: BTreeMap::from([("enable_thinking".to_owned(), json!(false))]),
                    ..StreamPolicy::default()
                },
                CancellationToken::new(),
                CancellationToken::new(),
                tx,
            )
            .await
        })
        .unwrap();
        let original = requests.recv_timeout(Duration::from_secs(1)).unwrap();
        let retry = requests.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(original["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(original["tool_choice"], "auto");
        assert_eq!(retry["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(retry["tool_choice"], "auto");
        assert_eq!(retry["max_tokens"], 232);
        assert_eq!(retry["tools"], original["tools"]);
        let mut streamed = String::new();
        let mut complete = None;
        for event in rx {
            match event {
                StreamEvent::Text { text, .. } => streamed.push_str(&text),
                StreamEvent::Complete(output) => complete = Some(output),
                StreamEvent::Usage { .. } => panic!("unexpected native usage event"),
                StreamEvent::Error(error) => panic!("unexpected stream error: {error}"),
            }
        }
        let complete = complete.unwrap();
        assert_eq!(streamed, complete.text);
        assert!(complete.text.contains("\"name\":\"command\""));
        assert_eq!(complete.usage.prompt_tokens, 100);
        assert_eq!(complete.usage.completion_tokens, 32);
    }

    #[test]
    fn reasoning_delimiters_do_not_consume_generation_slots() {
        #[derive(Default)]
        struct Sink {
            text: String,
            samples: usize,
        }
        impl TokenSink for Sink {
            fn on_token(&mut self, chunk: TokenChunk) -> Result<()> {
                self.samples += 1;
                self.text.push_str(&chunk.text);
                Ok(())
            }
            fn on_reasoning_delimiter(&mut self, chunk: TokenChunk) -> Result<()> {
                self.text.push_str(&chunk.text);
                Ok(())
            }
        }
        for answer in [false, true] {
            let (sender, receiver) = mpsc::channel();
            let mut collector = StreamCollector::default();
            for i in 0..150 {
                let delta = if answer && i == 149 {
                    json!({"content":"answer"})
                } else {
                    json!({"reasoning_content":"r"})
                };
                collector
                    .push(json!({"choices":[{"delta":delta}]}), &sender)
                    .unwrap();
            }
            collector
                .push(
                    json!({"choices":[{"delta":{},"finish_reason":"length"}],
                "usage":{"prompt_tokens":40,"completion_tokens":150}}),
                    &sender,
                )
                .unwrap();
            let output = collector.finish(&sender).unwrap();
            let mut sink = Sink::default();
            for (index, event) in receiver.try_iter().enumerate() {
                let StreamEvent::Text { kind, text } = event else {
                    panic!("text expected")
                };
                let token_id = openai_compatible_pseudo_token_id(kind, &text);
                kind.deliver(
                    &mut sink,
                    TokenChunk {
                        index: index as u32,
                        text,
                        token_id,
                    },
                )
                .unwrap();
            }
            assert_eq!(sink.samples, 150);
            assert_eq!(sink.text, output.text);
            assert_eq!(output.usage.completion_tokens, 150);
            assert_eq!(output.finish_reason, FinishReason::Length);
        }
    }

    #[test]
    fn tools_probe_requires_real_frames_and_allows_assistant_preamble() {
        for (name, arguments, emit_call, expected) in [
            (TOOL_PROBE_NAME, r#"{"ok":true}"#, true, true),
            (TOOL_PROBE_NAME, r#"{"ok":true}"#, false, false),
            ("wrong", r#"{"ok":true}"#, true, false),
            (TOOL_PROBE_NAME, r#"{"ok":false}"#, true, false),
        ] {
            let (tx, rx) = mpsc::channel();
            let mut collector = StreamCollector::default();
            let call = json!({"index":0,"function":{"name":name,"arguments":arguments}});
            let printed = json!({"tool_calls":[call.clone()]}).to_string();
            collector
                .push(json!({"choices":[{"delta":{"content":printed}}]}), &tx)
                .unwrap();
            if emit_call {
                collector
                    .push(json!({"choices":[{"delta":{"tool_calls":[call]}}]}), &tx)
                    .unwrap();
            }
            collector.finish(&tx).unwrap();
            drop(tx);
            let mut probe = CapabilityToolProbe::default();
            for event in rx {
                if let StreamEvent::Text { kind, text } = event {
                    let token_id = openai_compatible_pseudo_token_id(kind, &text);
                    let chunk = TokenChunk {
                        index: 0,
                        token_id,
                        text,
                    };
                    if kind == StreamTextKind::ToolCallEnvelope {
                        assert_eq!(
                            token_id,
                            openai_compatible_pseudo_token_id(
                                StreamTextKind::Synthetic,
                                &chunk.text
                            )
                        );
                    }
                    kind.deliver(&mut probe, chunk).unwrap();
                }
            }
            assert_eq!(probe.observed, expected);
        }
    }

    #[test]
    fn reasoning_examples_and_real_tool_calls_do_not_trigger_recovery() {
        let body = json!({
            "tools":[{"type":"function","function":{"name":"command"}}],
            "tool_choice":"auto"
        });
        let mut collector = StreamCollector {
            reasoning: "An example is <tool_calls><function=command></function></tool_calls>."
                .to_owned(),
            text: "Here is the answer.".to_owned(),
            finish_reason: Some(FinishReason::Stop),
            ..Default::default()
        };
        assert!(!collector.unexecuted_reasoning_tool_call(&body));
        collector.text.clear();
        collector
            .tool_calls
            .insert(0, ToolCallAccumulator::default());
        assert!(!collector.unexecuted_reasoning_tool_call(&body));
        collector.tool_calls.clear();
        collector.finish_reason = Some(FinishReason::Length);
        assert!(!collector.unexecuted_reasoning_tool_call(&body));
        collector.finish_reason = Some(FinishReason::Stop);
        collector.reasoning = "<tool_call><function=unknown></function></tool_call>".to_owned();
        assert!(collector.unexecuted_reasoning_tool_call(&body));
        assert!(!collector.advertised_reasoning_tool_call(&body));
        collector.finish_reason = Some(FinishReason::Length);
        assert!(collector.unexecuted_reasoning_tool_call(&body));
    }

    #[test]
    fn native_output_timing_ignores_roles_and_usage_but_includes_buffered_tools() {
        let (events, _receiver) = mpsc::channel();
        let mut collector = StreamCollector::default();
        collector
            .push(
                json!({"choices":[{"delta":{"role":"assistant","content":""}}]}),
                &events,
            )
            .unwrap();
        collector
            .push(
                json!({"usage":{"completion_tokens":0},"choices":[]}),
                &events,
            )
            .unwrap();
        assert!(collector.generation_timing.is_none());
        collector.push(json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"probe","arguments":"{"}}]}}]}), &events).unwrap();
        let first = collector.generation_timing.unwrap();
        collector.push(json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"}"}}]}}]}), &events).unwrap();
        let last = collector.generation_timing.unwrap();
        assert_eq!(first.first_output, last.first_output);
        assert!(last.last_output >= first.last_output);
        collector
            .push(
                json!({"usage":{"prompt_tokens":100000,"completion_tokens":246},"choices":[]}),
                &events,
            )
            .unwrap();
        assert_eq!(collector.generation_timing, Some(last));
        let output = collector.finish(&events).unwrap();
        assert_eq!(output.usage.completion_tokens, 246);
        assert_eq!(output.generation_timing, Some(last));
        assert!(serde_json::to_value(&output)
            .unwrap()
            .get("generation_timing")
            .is_none());
    }

    #[test]
    fn native_response_shape_checks_completed_sse_arguments_without_content() {
        let (events, _receiver) = mpsc::channel();
        let mut collector = StreamCollector::default();
        for delta in [
            json!({"choices":[{"delta":{"reasoning_content":"thinking"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"probe","arguments":"{\"value\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ] {
            collector.push(delta, &events).unwrap();
        }
        assert_eq!(
            collector.response_shape(),
            NativeResponseShape {
                finish_reason: "tool_calls",
                content_bytes: 0,
                reasoning_bytes: 8,
                tool_calls: 1,
                fragment_bytes_match: true,
                native_arguments_valid_json: true,
                envelope_arguments_valid_json: true,
            }
        );
        collector.tool_calls.get_mut(&0).unwrap().arguments.pop();
        let invalid = collector.response_shape();
        assert!(!invalid.fragment_bytes_match);
        assert!(!invalid.native_arguments_valid_json);
        assert!(!invalid.envelope_arguments_valid_json);
        assert!(invalid.anomalous());

        let mut native_incomplete = StreamCollector::default();
        native_incomplete
            .push(
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"probe","arguments":"{\"value\":1"}}]}}]}),
                &events,
            )
            .unwrap();
        let malformed_from_sse = native_incomplete.response_shape();
        assert!(malformed_from_sse.fragment_bytes_match);
        assert!(!malformed_from_sse.native_arguments_valid_json);
    }

    #[test]
    fn cancellation_does_not_deadlock_behind_many_fast_deltas() {
        let mut chunks = Vec::new();
        for _ in 0..256 {
            chunks.push(b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n".to_vec());
        }
        let base_url = validate_loopback_base_url(&spawn_sse_server(chunks, true)).unwrap();
        let loaded = Arc::new(LoadedBackend {
            client: Client::builder().build().unwrap(),
            base_url,
            runtime: runtime(),
            artifact: crate::ModelArtifact::openai_compatible_model("unused"),
            ctx_size: 1024,
            proven_capabilities: BTreeSet::new(),
            gate: Arc::new(GenerationGate {
                capacity: 2,
                active: Mutex::new(0),
                changed: Condvar::new(),
            }),
        });
        let cancellation = CancellationToken::new();
        let cancel_from_sink = cancellation.clone();
        let started = Instant::now();
        let result = generate(
            loaded,
            GenerateRequest::new("cancel"),
            &mut move |_chunk: TokenChunk| {
                cancel_from_sink.cancel();
                Ok(())
            },
            &cancellation,
        );
        assert!(matches!(result, Err(EngineError::Cancelled)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
