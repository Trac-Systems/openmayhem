//! Exact-attempt canonical finance observations from the configured trusted Core
//! peer RPC. Its authenticated service verifies the indexer's signed snapshot.
//! An arbitrary upstream HTTP response is never a financial authority.
pub mod intent;
pub mod negotiation;
pub mod offer;
pub mod provider;
pub mod quote;
pub mod recovery;
use crate::{
    attempts::{Binding, Digest},
    discovery::{hex, Context, Identity, Proof},
    invalid, require, Error, Result,
};
use mayhem_proto::proxy::{
    finance::{
        ProxyReservationClosure, ProxySettlementPolicy, ProxySpendAuthorization, ProxyUsageReceipt,
    },
    PROXY_MAX_SAFE_INTEGER,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use url::Url;

const MAX_BYTES: usize = 131072;
const FRESHNESS: Duration = Duration::from_secs(15);
const PUBLICATION_WAIT: Duration = Duration::from_secs(10);
const PUBLICATION_ATTEMPTS: usize = 10;
// One foreground purchase may await asynchronous admission longer than one
// observation remains fresh. This never extends a signed response's lifetime.
pub(crate) const ADMISSION_WAIT: Duration = Duration::from_secs(60);

fn financial_code(code: &str) -> Option<&'static str> {
    match code {
        "proxy_financial_pending" => Some("proxy_financial_pending"),
        "proxy_financial_busy" => Some("proxy_financial_busy"),
        "proxy_financial_unavailable" => Some("proxy_financial_unavailable"),
        "proxy_financial_snapshot_changed" => Some("proxy_financial_snapshot_changed"),
        "proxy_financial_invalid" => Some("proxy_financial_invalid"),
        "proxy_financial_rejected" => Some("proxy_financial_rejected"),
        "proxy_financial_unknown" => Some("proxy_financial_unknown"),
        _ => None,
    }
}

pub(crate) fn diagnostic_code(error: &Error) -> &'static str {
    if let Error::Http { code, .. } = error {
        if let Some(code) = financial_code(code) {
            return code;
        }
    }
    if observation_retryable(error) {
        if matches!(error, Error::Http { .. }) {
            "proxy_financial_unknown"
        } else {
            "proxy_financial_unavailable"
        }
    } else {
        "proxy_financial_invalid"
    }
}

fn mark_unknown(error: &Error, unknown: Option<&AtomicBool>) {
    if diagnostic_code(error) == "proxy_financial_unknown" {
        if let Some(unknown) = unknown {
            unknown.store(true, Ordering::Relaxed);
        }
    }
}

// Legacy peers conflate temporary and permanent failures. A deadline cannot
// promote any such reply into authority for another purchase, even if later
// reads merely time out. This one sticky bit is diagnostic, never financial proof.
pub(crate) fn admission_timeout(unknown: Option<&AtomicBool>) -> Error {
    if unknown.is_some_and(|value| value.load(Ordering::Relaxed)) {
        Error::Http {
            status: 503,
            code: "proxy_financial_unknown".into(),
        }
    } else {
        Error::FinancialAdmissionUnavailable
    }
}

pub(crate) fn observation_retryable(error: &Error) -> bool {
    match error {
        Error::Http { status, code } => {
            !matches!(
                code.as_str(),
                "proxy_financial_invalid" | "proxy_financial_rejected"
            ) && (*status == 429 || (500..600).contains(status))
        }
        Error::Transport(error) => transient_transport(error),
        Error::FinancialAdmissionUnavailable => true,
        _ => false,
    }
}

// Only fixed codes cross the diagnostic boundary. Neither error messages nor
// arbitrary peer fields become a log string or authority to retry bad proofs.
async fn observation_http_error(response: &mut reqwest::Response) -> Result<Error> {
    let status = response.status().as_u16();
    require(
        response
            .content_length()
            .is_none_or(|n| n <= MAX_BYTES as u64),
        "financial error response exceeds bound",
    )?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Error::Transport)? {
        require(
            bytes.len().saturating_add(chunk.len()) <= MAX_BYTES,
            "financial error response exceeds bound",
        )?;
        bytes.extend_from_slice(&chunk);
    }
    let value = serde_json::from_slice::<Value>(&bytes).ok();
    let code = match value.as_ref().and_then(|v| v.get("code")) {
        Some(Value::String(code)) => financial_code(code).unwrap_or("proxy_financial_invalid"),
        Some(_) => "proxy_financial_invalid",
        None => "canonical_financial_observation_unavailable", // Older peer RPCs.
    };
    Ok(Error::Http {
        status,
        code: code.into(),
    })
}

fn transient_transport(error: &reqwest::Error) -> bool {
    if error.is_timeout() || error.is_connect() || error.is_body() {
        return true;
    }
    // reqwest 0.13 can wrap an interrupted body read in a Decode error. Do
    // not retry arbitrary decoding failures, only its nested transport cause.
    if error.is_decode() {
        let mut cause = std::error::Error::source(error);
        while let Some(source) = cause {
            if source
                .downcast_ref::<reqwest::Error>()
                .is_some_and(|error| error.is_body() || error.is_timeout() || error.is_connect())
            {
                return true;
            }
            cause = source.source();
        }
    }
    false
}

// The existing peer RPC reports application rejection inside HTTP 200 and does
// not provide a machine-readable busy code. Recognize only its exact temporary
// journal/snapshot conflicts; invalid signatures, insufficient funds and unknown errors
// are never treated as backpressure. This is transport compatibility, not a
// relaxation of canonical admission or a retry of model execution.
fn publication_retryable(reply: &Value) -> bool {
    reply["ok"] == false
        && reply["accepted"] == false
        && reply["status"] == "rejected"
        && matches!(reply["message"].as_str(), Some(
            "Proxy publication journal: another operation in this provider/policy scope is pending or an accounting dependency is reserved; recover it before retrying."
            | "Proxy publication journal: active publication capacity reached; retry the same operation."
            | "Proxy publication journal: pending capacity reached."
            | "Proxy publication journal: admission dependencies changed; retry the same operation."
            // Another admitted operation can update an exact accounting key,
            // or advance the epoch, while the canonical preflight awaits I/O.
            // The peer rejects that stale snapshot before dispatch. Revalidate
            // the identical envelope; never reuse the stale proof as authority.
            | "Proxy canonical snapshot unavailable: registry state changed during validation."
            | "Proxy canonical snapshot unavailable: canonical context changed."
        ))
}

fn publication_backoff(attempt: usize) -> Duration {
    Duration::from_millis(250u64 << attempt.min(2))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Accepted {
    #[serde(rename = "type")]
    kind: String,
    pub accepted_terms: String,
    pub authorization: ProxySpendAuthorization,
    pub settlement_policy: ProxySettlementPolicy,
    pub max_checkpoints: u64,
    result: Value,
    recorded_at: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    ok: bool,
    schema_version: u32,
    lane: String,
    accepted_terms: String,
    request_nonce: String,
    requester: String,
    context: Context,
    proof: Proof,
    accepted: Accepted,
    session: Value,
    reservation: Value,
    billing: Value,
    receipt_head: Value,
    resolution: Value,
    expiry: Value,
}

/// Created only by a successful bounded, challenge-bound trusted peer read.
/// Holding this value never reserves a model slot or permits a duplicate POST.
pub struct Observation {
    wire: Wire,
    started: Instant,
}
impl Observation {
    pub fn confirms_waiver(&self, expected: &ProxyReservationClosure) -> Result<bool> {
        require(
            self.started.elapsed() <= FRESHNESS,
            "canonical financial observation expired",
        )?;
        let record = &self.wire.resolution;
        if record.is_null() {
            return Ok(false);
        }
        let actual: ProxyReservationClosure = serde_json::from_value(record["closure"].clone())?;
        let t = &self.wire.accepted.authorization.terms;
        actual
            .verify(t, crate::receipts::verify_signature)
            .map_err(|_| invalid("canonical waiver signatures rejected"))?;
        require(
            &actual == expected
                && record["type"] == "proxy_execution_resolution"
                && record["accepted_terms"] == self.wire.accepted_terms
                && record["result"]["ok"] == true
                && record["result"]["retry_safe"] == true
                && record["result"]["retained_au"] == "0"
                && record["recorded_at"]
                    == format!(
                        "proxy/close/{}",
                        actual
                            .body
                            .digest()
                            .map_err(|_| invalid("invalid waiver"))?
                    ),
            "canonical waiver conflicts with retained outcome",
        )?;
        let r = &self.wire.reservation;
        require(
            r["status"] == "closed"
                && r["reservation_id"] == t.reservation_id
                && r["user"] == t.buyer_pubkey
                && r["provider"] == t.offer.provider_pubkey
                && r["rail"] == serde_json::to_value(t.rail)?
                && !r["closed_at"].is_null(),
            "canonical waiver reservation differs",
        )?;
        Ok(true)
    }
    pub fn receipt_head(&self) -> Result<Option<ProxyUsageReceipt>> {
        require(
            self.started.elapsed() <= FRESHNESS,
            "canonical financial observation expired",
        )?;
        let head = &self.wire.receipt_head;
        if head.is_null() {
            return Ok(None);
        }
        let receipt: ProxyUsageReceipt = serde_json::from_value(head["receipt"].clone())?;
        let accepted = &self.wire.accepted;
        receipt
            .verify(
                &accepted.authorization.terms,
                &accepted.settlement_policy,
                None,
                crate::receipts::verify_signature,
            )
            .map_err(|_| invalid("canonical receipt signatures rejected"))?;
        require(
            head["type"] == "canonical_receipt_head"
                && head["lane"] == "proxy"
                && head["accepted_terms"] == self.wire.accepted_terms
                && receipt.body.accepted_terms == self.wire.accepted_terms
                && head["receipt_hash"]
                    == receipt
                        .body
                        .digest()
                        .map_err(|_| invalid("invalid canonical receipt"))?
                && head["receipt_seq"] == receipt.body.seq
                && head["settlement_ready"] == receipt.body.final_receipt,
            "canonical receipt differs",
        )?;
        Ok(Some(receipt))
    }
    /// Exact canonical finalization resolves only the financial part of recovery.
    /// It does not prove backend capacity was released or a payout delivered.
    pub fn confirms_receipt(&self, expected: &ProxyUsageReceipt) -> Result<bool> {
        let Some(actual) = self.receipt_head()? else {
            return Ok(false);
        };
        if !actual.body.final_receipt {
            return Ok(false);
        }
        require(
            &actual == expected,
            "canonical final receipt conflicts with retained outcome",
        )?;
        let t = &self.wire.accepted.authorization.terms;
        let r = &self.wire.reservation;
        require(
            r["status"] == "closed"
                && r["reservation_id"] == t.reservation_id
                && r["user"] == t.buyer_pubkey
                && r["provider"] == t.offer.provider_pubkey
                && r["rail"] == serde_json::to_value(t.rail)?
                && !r["closed_at"].is_null(),
            "canonical financial closure differs",
        )?;
        Ok(true)
    }
    pub fn accepted(&self) -> &Accepted {
        &self.wire.accepted
    }
    pub fn proof(&self) -> &Proof {
        &self.wire.proof
    }
    pub fn has_receipt(&self) -> bool {
        !self.wire.receipt_head.is_null()
    }
    pub fn is_closed(&self) -> bool {
        !self.wire.resolution.is_null() || !self.wire.expiry.is_null()
    }
    /// A fresh still-reserved financial observation is one prerequisite only.
    /// The controller must independently acquire capacity and enforce its durable
    /// dispatch fence. Recovery cannot use this to resubmit unknown prior work.
    pub fn initial_binding(&self) -> Result<Binding> {
        let w = &self.wire;
        let t = &w.accepted.authorization.terms;
        require(
            self.started.elapsed() <= FRESHNESS,
            "canonical financial observation expired",
        )?;
        require(
            !self.has_receipt() && !self.is_closed(),
            "attempt already has execution or closure evidence",
        )?;
        require(
            w.context.epoch < t.reservation_expires_after_epoch,
            "reservation no longer admits new execution",
        )?;
        self.reserved_binding()
    }
    fn reserved_binding(&self) -> Result<Binding> {
        let w = &self.wire;
        let t = &w.accepted.authorization.terms;
        let s = &w.session;
        let r = &w.reservation;
        let a = &w.billing;
        require(
            s["type"] == "targeted_spend_session"
                && s["lane"] == "proxy"
                && s["accepted_terms"] == w.accepted_terms
                && s["settlement_ready"] == false
                && s["max_spend_au"] == t.max_spend_au.to_string()
                && s["closed_at"].is_null()
                && s["authorization"] == serde_json::to_value(&w.accepted.authorization)?
                && s["settlement_policy"] == serde_json::to_value(&w.accepted.settlement_policy)?,
            "reserved session differs",
        )?;
        for v in [s, r] {
            require(
                v["billing_id"] == t.billing_id
                    && v["billing_attempt"] == t.billing_attempt
                    && v["billing_epoch"] == t.billing_epoch
                    && v["session_id"] == t.session_id
                    && v["reservation_id"] == t.reservation_id
                    && v["user"] == t.buyer_pubkey
                    && v["provider"] == t.offer.provider_pubkey
                    && v["payout_revision"] == t.payout_revision
                    && v["rail"] == serde_json::to_value(t.rail)?,
                "financial identity differs",
            )?;
        }
        require(
            r["type"] == "receipt_reservation_identity"
                && r["lane"] == "proxy"
                && r["accepted_terms"] == w.accepted_terms
                && r["status"] == "active",
            "reservation is not active",
        )?;
        require(
            a["type"] == "proxy_billing_anchor"
                && a["lane"] == "proxy"
                && a["billing_id"] == t.billing_id
                && a["user"] == t.buyer_pubkey
                && a["rail"] == serde_json::to_value(t.rail)?
                && a["request_hash"] == t.request_hash
                && a["endpoint_contract"] == t.endpoint_contract
                && a["latest_attempt"] == t.billing_attempt
                && a["latest_accepted_terms"] == w.accepted_terms
                && a["active_reservation_id"] == t.reservation_id
                && a["retry_blocked"] == false
                && a["spent_au"] == t.prior_spend_au.to_string()
                && a["reserved_au"] == t.max_spend_au.to_string()
                && a["max_total_spend_au"] == t.max_total_spend_au.to_string(),
            "billing anchor is not active for this attempt",
        )?;
        binding(&w.accepted)
    }
}

fn binding(accepted: &Accepted) -> Result<Binding> {
    terms_binding(&accepted.authorization.terms)
}
pub(crate) fn terms_binding(t: &mayhem_proto::proxy::finance::ProxySpendTerms) -> Result<Binding> {
    let d = |s: &str| Digest::new(s).map_err(|_| invalid("invalid financial digest"));
    Ok(Binding {
        request_hash: d(&t.request_hash)?,
        endpoint: t.offer.endpoint,
        contract_version: t.contract_version,
        provider_pubkey: d(&t.offer.provider_pubkey)?,
        market_id: d(&t.offer.market_id)?,
        offer_digest: d(&t.offer.digest().map_err(|_| invalid("invalid offer"))?)?,
        endpoint_contract: d(&t.endpoint_contract)?,
        metering_policy: d(&t.offer.metering_policy_hash)?,
        accepted_terms: d(&t.digest().map_err(|_| invalid("invalid financial terms"))?)?,
        reservation: d(&t.reservation_id)?,
        capacity_lease: d(&t.capacity_lease)?,
        connection_digest: d(&t.connection_digest)?,
        connection_revision: t.connection_revision,
        recipe_digest: d(&t.recipe_hash)?,
        rail: t.rail,
    })
}

/// Immutable owned evidence retained from the initial canonical observation.
/// Deserializing it never renews freshness or authorizes another execution.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retained {
    accepted: Accepted,
    context: Context,
    proof: Proof,
}
impl std::fmt::Debug for Retained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetainedFinancialAcceptance")
            .finish_non_exhaustive()
    }
}
impl Retained {
    pub(crate) fn capture(observation: &Observation) -> Result<Self> {
        observation.initial_binding()?;
        Ok(Self::from_observation(observation))
    }
    /// Closure evidence only: expiry prohibits new execution, but must not
    /// prevent returning a still-reserved, provably unspent balance.
    pub(crate) fn capture_for_unsent_closure(observation: &Observation) -> Result<Self> {
        require(
            observation.started.elapsed() <= FRESHNESS
                && !observation.has_receipt()
                && !observation.is_closed(),
            "canonical reservation is not open for nonexecution closure",
        )?;
        observation.reserved_binding()?;
        Ok(Self::from_observation(observation))
    }
    fn from_observation(observation: &Observation) -> Self {
        Self {
            accepted: observation.wire.accepted.clone(),
            context: observation.wire.context.clone(),
            proof: observation.wire.proof.clone(),
        }
    }
    pub fn accepted(&self) -> &Accepted {
        &self.accepted
    }
    pub fn context(&self) -> &Context {
        &self.context
    }
    pub fn validate_for(&self, expected: &Binding) -> Result<()> {
        let t = &self.accepted.authorization.terms;
        t.validate()
            .map_err(|_| invalid("invalid retained terms"))?;
        self.proof.validate()?;
        self.context.identity().validate()?;
        require(
            self.accepted.accepted_terms
                == t.digest().map_err(|_| invalid("invalid retained terms"))?
                && self
                    .accepted
                    .settlement_policy
                    .digest()
                    .map_err(|_| invalid("invalid retained policy"))?
                    == t.settlement_policy_hash
                && t.network_id == self.context.network_id
                && t.msb_bootstrap == self.context.msb_bootstrap
                && t.subnet_bootstrap == self.context.subnet_bootstrap
                && binding(&self.accepted)? == *expected,
            "retained financial evidence differs",
        )
    }
}

pub struct Client {
    http: reqwest::Client,
    endpoint: Url,
    publication_endpoint: Url,
    identity: Identity,
    requester: String,
    // Bounded control I/O; it neither occupies nor represents inference slots.
    slots: tokio::sync::Semaphore,
}
impl Client {
    /// Separate bounded control permits for background registration observations.
    /// These must not consume the permits needed to accept or close paid work.
    pub(crate) fn presence_reader(&self, max_reads: usize) -> Result<Self> {
        require(
            (1..=64).contains(&max_reads),
            "invalid presence reader capacity",
        )?;
        Ok(Self {
            http: self.http.clone(),
            endpoint: self.endpoint.clone(),
            publication_endpoint: self.publication_endpoint.clone(),
            identity: self.identity.clone(),
            requester: self.requester.clone(),
            slots: tokio::sync::Semaphore::new(max_reads),
        })
    }
    pub fn new(
        rpc_base: &str,
        identity: Identity,
        requester: String,
        max_reads: usize,
    ) -> Result<Self> {
        identity.validate()?;
        require(
            hex(&requester) && (1..=64).contains(&max_reads),
            "invalid financial client configuration",
        )?;
        let base = Url::parse(&format!("{}/", rpc_base.trim_end_matches('/')))
            .map_err(|_| invalid("invalid peer RPC URL"))?;
        require(
            matches!(base.scheme(), "http" | "https")
                && base.username().is_empty()
                && base.password().is_none()
                && base.query().is_none()
                && base.fragment().is_none(),
            "invalid peer RPC URL",
        )?;
        require(
            base.scheme() == "https"
                || matches!(base.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback())
                || matches!(base.host(), Some(url::Host::Ipv6(ip)) if ip.is_loopback()),
            "financial peer RPC requires HTTPS or literal loopback HTTP",
        )?;
        let endpoint = base
            .join("proxy/financial-state")
            .map_err(|_| invalid("invalid peer RPC path"))?;
        let publication_endpoint = base
            .join("contract/feature")
            .map_err(|_| invalid("invalid peer RPC path"))?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(FRESHNESS)
            .build()
            .map_err(Error::Transport)?;
        Ok(Self {
            http,
            endpoint,
            publication_endpoint,
            identity,
            requester,
            slots: tokio::sync::Semaphore::new(max_reads),
        })
    }
    pub(crate) fn identity(&self) -> &Identity {
        &self.identity
    }
    pub(crate) fn requester(&self) -> &str {
        &self.requester
    }
    /// Only the buyer's durable recovery controller calls this with its saved
    /// envelope. Acknowledgment is not canonical reservation confirmation.
    pub(crate) async fn submit_reservation(
        &self,
        authorization: &ProxySpendAuthorization,
        at: u64,
    ) -> Result<()> {
        self.submit_reservation_tracked(authorization, at, None)
            .await
    }
    async fn submit_reservation_tracked(
        &self,
        authorization: &ProxySpendAuthorization,
        at: u64,
        unknown: Option<&AtomicBool>,
    ) -> Result<()> {
        let t = &authorization.terms;
        authorization
            .verify(crate::receipts::verify_signature)
            .map_err(|_| invalid("reservation signatures rejected"))?;
        require(
            at <= PROXY_MAX_SAFE_INTEGER
                && t.network_id == self.identity.network_id
                && t.msb_bootstrap == self.identity.msb_bootstrap
                && t.subnet_bootstrap == self.identity.subnet_bootstrap
                && t.buyer_pubkey == self.requester,
            "reservation publication identity differs",
        )?;
        let digest = t
            .digest()
            .map_err(|_| invalid("invalid reservation terms"))?;
        self.submit_feature_tracked(
            format!("proxy/spend/{digest}"),
            json!({"op":"proxy_spend_reserve","authorization":authorization,"at":at}),
            unknown,
        )
        .await
    }
    /// Submit the same durable, dual-signed receipt through the existing canonical
    /// publication journal. HTTP success is NOT settlement confirmation. Ambiguous
    /// submission must be followed by observation of the same accepted terms.
    pub async fn submit_receipt(
        &self,
        authorization: &ProxySpendAuthorization,
        policy: &ProxySettlementPolicy,
        receipt: &ProxyUsageReceipt,
    ) -> Result<()> {
        let t = &authorization.terms;
        require(
            t.network_id == self.identity.network_id
                && t.msb_bootstrap == self.identity.msb_bootstrap
                && t.subnet_bootstrap == self.identity.subnet_bootstrap
                && t.offer.provider_pubkey == self.requester,
            "financial publication identity differs",
        )?;
        authorization
            .verify(crate::receipts::verify_signature)
            .map_err(|_| invalid("accepted signatures rejected"))?;
        receipt
            .verify(t, policy, None, crate::receipts::verify_signature)
            .map_err(|_| invalid("receipt signatures rejected"))?;
        let key = format!(
            "proxy/usage/{}",
            receipt
                .body
                .digest()
                .map_err(|_| invalid("invalid receipt"))?
        );
        self.submit_feature(
            key,
            json!({"op":"proxy_record_usage","provider":self.requester,"receipt":receipt}),
        )
        .await
    }
    pub async fn submit_waiver(
        &self,
        authorization: &ProxySpendAuthorization,
        closure: &ProxyReservationClosure,
    ) -> Result<()> {
        let t = &authorization.terms;
        require(
            t.network_id == self.identity.network_id
                && t.msb_bootstrap == self.identity.msb_bootstrap
                && t.subnet_bootstrap == self.identity.subnet_bootstrap
                && t.offer.provider_pubkey == self.requester,
            "financial publication identity differs",
        )?;
        authorization
            .verify(crate::receipts::verify_signature)
            .map_err(|_| invalid("accepted signatures rejected"))?;
        closure
            .verify(t, crate::receipts::verify_signature)
            .map_err(|_| invalid("waiver signatures rejected"))?;
        let key = format!(
            "proxy/close/{}",
            closure
                .body
                .digest()
                .map_err(|_| invalid("invalid waiver"))?
        );
        self.submit_feature(
            key,
            json!({"op":"proxy_close_reservation","provider":self.requester,"closure":closure}),
        )
        .await
    }
    /// Buyer-only release under the ORIGINAL opt-in policy and canonical epoch.
    /// This never proves execution stopped and cannot authorize redispatch.
    pub async fn submit_expiry(
        &self,
        observation: &Observation,
        expiry: &mayhem_proto::proxy::finance::ProxyReservationExpiry,
    ) -> Result<()> {
        let t = &observation.accepted().authorization.terms;
        require(
            observation.started.elapsed() <= FRESHNESS
                && t.network_id == self.identity.network_id
                && t.msb_bootstrap == self.identity.msb_bootstrap
                && t.subnet_bootstrap == self.identity.subnet_bootstrap
                && t.buyer_pubkey == self.requester,
            "buyer expiry identity or observation differs",
        )?;
        observation
            .accepted()
            .authorization
            .verify(crate::receipts::verify_signature)
            .map_err(|_| invalid("accepted signatures rejected"))?;
        expiry
            .verify(
                t,
                &observation.accepted().settlement_policy,
                observation.wire.context.epoch,
                crate::receipts::verify_signature,
            )
            .map_err(|_| invalid("expiry policy, epoch or signature rejected"))?;
        let key = format!(
            "proxy/expire/{}",
            expiry
                .body
                .digest()
                .map_err(|_| invalid("invalid expiry"))?
        );
        self.submit_feature(
            key,
            json!({"op":"proxy_expire_reservation","buyer":self.requester,"expiry":expiry}),
        )
        .await
    }
    async fn submit_feature(&self, key: String, value: Value) -> Result<()> {
        self.submit_feature_tracked(key, value, None).await
    }
    async fn submit_feature_tracked(
        &self,
        key: String,
        value: Value,
        unknown: Option<&AtomicBool>,
    ) -> Result<()> {
        let _permit = self
            .slots
            .try_acquire()
            .map_err(|_| Error::FinancialAdmissionUnavailable)?;
        let bytes = serde_json::to_vec(&json!({"feature":"mayhem","key":key,"value":value}))?;
        require(
            bytes.len() <= MAX_BYTES,
            "financial publication exceeds bound",
        )?;
        let started = Instant::now();
        for attempt in 0..PUBLICATION_ATTEMPTS {
            let remaining = PUBLICATION_WAIT
                .checked_sub(started.elapsed())
                .ok_or_else(|| admission_timeout(unknown))?;
            let result = tokio::time::timeout(remaining, self.submit_feature_once(&bytes))
                .await
                .map_err(|_| admission_timeout(unknown))?;
            if let Err(error) = &result {
                mark_unknown(error, unknown);
            }
            let retry = match &result {
                Ok(reply) => publication_retryable(reply),
                Err(Error::Http { status, .. }) => *status == 429 || (500..600).contains(status),
                Err(Error::Transport(error)) => transient_transport(error),
                _ => false,
            };
            if retry {
                // Ambiguous delivery retries the original serialized envelope.
                // The canonical journal retains its nonce and dispatch evidence;
                // this acknowledgment never authorizes inference or settlement.
                if attempt + 1 == PUBLICATION_ATTEMPTS {
                    return Err(admission_timeout(unknown));
                }
                let delay = publication_backoff(attempt);
                if started.elapsed() + delay >= PUBLICATION_WAIT {
                    return Err(admission_timeout(unknown));
                }
                tokio::time::sleep(delay).await;
                continue;
            }
            let reply = result?;
            require(
                (reply["ok"] == true
                    && reply["accepted"] != false
                    && reply["result"]["ok"] != false)
                    || (reply["accepted"] == true && reply["status"] == "pending"),
                "financial publication rejected or unconfirmed",
            )?;
            // This is only a publication acknowledgment. Every caller still
            // requires exact signed canonical evidence before spending/releasing.
            return Ok(());
        }
        unreachable!()
    }

    async fn submit_feature_once(&self, bytes: &[u8]) -> Result<Value> {
        let mut response = self
            .http
            .post(self.publication_endpoint.clone())
            .header("content-type", "application/json")
            .body(bytes.to_vec())
            .send()
            .await
            .map_err(Error::Transport)?;
        if !response.status().is_success() {
            return Err(Error::Http {
                status: response.status().as_u16(),
                code: "financial_publication_unavailable".into(),
            });
        }
        require(
            response
                .content_length()
                .is_none_or(|n| n <= MAX_BYTES as u64),
            "financial reply exceeds bound",
        )?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(Error::Transport)? {
            require(
                bytes.len().saturating_add(chunk.len()) <= MAX_BYTES,
                "financial reply exceeds bound",
            )?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
    pub async fn observe(&self, authorization: &ProxySpendAuthorization) -> Result<Observation> {
        self.observe_with_attempts(authorization, 3, None).await
    }

    // Only the reservation publication path waits for asynchronous canonical
    // admission. Regular finance reads keep their smaller retry budget.
    pub(crate) async fn observe_published(
        &self,
        authorization: &ProxySpendAuthorization,
    ) -> Result<Observation> {
        self.observe_with_attempts(authorization, 12, None).await
    }

    async fn observe_with_attempts(
        &self,
        authorization: &ProxySpendAuthorization,
        attempts: usize,
        unknown: Option<&AtomicBool>,
    ) -> Result<Observation> {
        // Publication can be durably accepted just before the canonical read
        // becomes available. Retry only this read, with a fresh challenge each
        // time; never resubmit money or execute inference from an HTTP ACK.
        let started = Instant::now();
        for attempt in 0..attempts {
            let remaining = FRESHNESS
                .checked_sub(started.elapsed())
                .ok_or_else(|| admission_timeout(unknown))?;
            let result = tokio::time::timeout(remaining, self.observe_once(authorization))
                .await
                .map_err(|_| admission_timeout(unknown))?;
            if let Err(error) = &result {
                mark_unknown(error, unknown);
            }
            let retry = result.as_ref().err().is_some_and(observation_retryable);
            if !retry || attempt + 1 == attempts {
                return result;
            }
            let delay = publication_backoff(attempt);
            if started.elapsed() + delay >= FRESHNESS {
                return result;
            }
            tokio::time::sleep(delay).await;
        }
        unreachable!()
    }

    async fn observe_once(&self, authorization: &ProxySpendAuthorization) -> Result<Observation> {
        let t = &authorization.terms;
        t.validate()
            .map_err(|_| invalid("invalid financial terms"))?;
        require(
            t.network_id == self.identity.network_id
                && t.msb_bootstrap == self.identity.msb_bootstrap
                && t.subnet_bootstrap == self.identity.subnet_bootstrap
                && [&t.buyer_pubkey, &t.offer.provider_pubkey].contains(&&self.requester),
            "financial request identity differs",
        )?;
        let digest = t.digest().map_err(|_| invalid("invalid financial terms"))?;
        let observed = self.read_accepted(&digest).await?;
        require(
            observed.accepted().authorization == *authorization,
            "accepted financial record differs",
        )?;
        Ok(observed)
    }

    /// Lost-controller recovery can query *only* closed attempts for this provider.
    /// No dispatch capability or response body leaves this function.
    pub async fn controller_closure(
        &self,
        digest: &Digest,
        market: &str,
        membership: u64,
    ) -> Result<()> {
        let observation = self.read_accepted(digest.as_str()).await?;
        let a = &observation.accepted().authorization;
        a.verify(crate::receipts::verify_signature)
            .map_err(|_| invalid("invalid acceptance signatures"))?;
        let t = &a.terms;
        require(
            t.offer.provider_pubkey == self.requester
                && t.offer.market_id == market
                && t.offer.membership_revision <= membership
                && t.network_id == self.identity.network_id
                && t.msb_bootstrap == self.identity.msb_bootstrap
                && t.subnet_bootstrap == self.identity.subnet_bootstrap
                && t.digest().is_ok_and(|v| v == digest.as_str()),
            "recovery acceptance belongs to another listing",
        )?;
        require(
            observation.financial_outcome()?.is_some(),
            "reservation is still open",
        )
    }

    async fn read_accepted(&self, digest: &str) -> Result<Observation> {
        let _permit = self
            .slots
            .try_acquire()
            .map_err(|_| Error::FinancialAdmissionUnavailable)?;
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).map_err(|_| invalid("financial challenge unavailable"))?;
        let nonce = nonce.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let started = Instant::now();
        let mut response = self
            .http
            .post(self.endpoint.clone())
            .json(&json!({"accepted_terms":digest,"request_nonce":nonce}))
            .send()
            .await
            .map_err(Error::Transport)?;
        if !response.status().is_success() {
            return Err(observation_http_error(&mut response).await?);
        }
        require(
            response
                .content_length()
                .is_none_or(|n| n <= MAX_BYTES as u64),
            "financial response exceeds bound",
        )?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(Error::Transport)? {
            require(
                bytes.len().saturating_add(chunk.len()) <= MAX_BYTES,
                "financial response exceeds bound",
            )?;
            bytes.extend_from_slice(&chunk);
        }
        let w: Wire = serde_json::from_slice(&bytes)?;
        require(
            started.elapsed() <= FRESHNESS
                && w.ok
                && w.schema_version == 1
                && w.lane == "proxy"
                && w.requester == self.requester
                && w.request_nonce == nonce
                && w.accepted_terms == digest
                && w.context.identity() == self.identity
                && w.context.epoch <= PROXY_MAX_SAFE_INTEGER,
            "financial response binding differs",
        )?;
        w.proof.validate()?;
        let t = &w.accepted.authorization.terms;
        let a = &w.accepted;
        require(
            a.kind == "proxy_accepted_spend"
                && a.accepted_terms == digest
                && a.max_checkpoints <= PROXY_MAX_SAFE_INTEGER
                && a.recorded_at == format!("proxy/spend/{digest}")
                && a.result["ok"] == true
                && a.result["op"] == "proxySpendReserve"
                && a.result["accepted_terms"] == digest
                && a.settlement_policy
                    .digest()
                    .map_err(|_| invalid("invalid settlement policy"))?
                    == t.settlement_policy_hash,
            "accepted financial record differs",
        )?;
        Ok(Observation { wire: w, started })
    }
}

#[cfg(test)]
mod publication_recovery;
