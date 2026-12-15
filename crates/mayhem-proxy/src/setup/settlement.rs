//! A local policy change must never sign another enrollment or offer.
//! Each acceptance binds the original draft, terms and exact supervised Run.
use super::*;
use serde_json::json;

#[derive(Deserialize)]
struct Reference {
    settlement_policy: ProxySettlementPolicy,
    settlement_policy_hash: String,
}

fn reference() -> Result<ProxySettlementPolicy> {
    let v: Reference = serde_json::from_str(include_str!(
        "../../../../config/proxy/platform-commercial-policy-v1.json"
    ))
    .map_err(|_| Error::Invalid)?;
    require(v.settlement_policy.digest().map_err(|_| Error::Invalid)? == v.settlement_policy_hash)?;
    Ok(v.settlement_policy)
}

/// Reference for review only. Never change an installed policy on upgrade.
pub fn platform_policy(network: &Identity) -> Result<Option<ProxySettlementPolicy>> {
    admission::mainnet_origin(network)
        .map(|_| reference())
        .transpose()
}

pub(super) fn check(network: &Identity, policy: &ProxySettlementPolicy) -> Result<()> {
    if platform_policy(network)?.is_some_and(|p| p != *policy) {
        return Err(Error::SettlementPolicy);
    }
    Ok(())
}

#[derive(Serialize)]
pub struct SettlementReview {
    pub provider_pubkey: Digest,
    pub market_id: String,
    pub revision: u64,
    pub current_policy: ProxySettlementPolicy,
    pub current_hash: String,
    pub platform_policy: ProxySettlementPolicy,
    pub platform_hash: String,
    pub published: bool,
    pub controller_to_retire: Option<String>,
    pub acceptance_digest: Option<Digest>,
}

fn review(record: &Record, run: Option<&RunReport>) -> Result<SettlementReview> {
    let policy = reference()?;
    let platform_hash = policy.digest().map_err(|_| Error::Invalid)?;
    let current_hash = record
        .input
        .settlement_policy
        .digest()
        .map_err(|_| Error::Invalid)?;
    let changed = current_hash != platform_hash;
    let controller_to_retire = run
        .filter(|_| changed)
        .map(|r| r.plan.launch.child_name.clone());
    let bytes = mayhem_proto::stable_json_bytes(&json!({
        "id":record.id, "revision":record.revision, "binding":record.binding()?,
        "run":run.map(|r| &r.plan.plan_digest), "policy":platform_hash
    }))
    .map_err(|_| Error::Invalid)?;
    Ok(SettlementReview {
        provider_pubkey: record.input.provider_pubkey.clone(),
        market_id: record.input.membership.market_id.clone(),
        revision: record.revision,
        current_policy: record.input.settlement_policy.clone(),
        current_hash,
        platform_policy: policy,
        platform_hash,
        published: record
            .publication
            .as_ref()
            .is_some_and(publication::Attempt::complete),
        controller_to_retire,
        acceptance_digest: changed
            .then(|| Digest::hash("mayhem/proxy/setup-settlement-approval/v1", &[&bytes])),
    })
}

impl Store {
    pub fn settlement_review(&self) -> Result<SettlementReview> {
        let guard = store::Guard::open(&self.directory)?;
        let record = guard.read()?.ok_or(Error::Missing)?;
        let run = run::inspect_locked(&guard, &record)?;
        review(&record, run.as_ref())
    }

    /// The caller must display the prior review and obtain explicit consent.
    /// No peer writes, no model calls and no automatic new controller.
    pub async fn accept_platform_policy(
        &self,
        expected: &Digest,
        peer: &str,
        timeout_ms: u64,
        host: Option<&dyn RunLifecycle>,
    ) -> Result<SettlementReview> {
        let guard = store::Guard::open(&self.directory)?;
        let mut record = guard.read()?.ok_or(Error::Missing)?;
        let run = run::inspect_locked(&guard, &record)?;
        let plan = review(&record, run.as_ref())?;
        if plan.acceptance_digest.as_ref() != Some(expected) {
            return Err(Error::Conflict);
        }
        let previous = record.binding()?;
        if record.input.connection()? != record.connection {
            return Err(Error::ConnectionChanged);
        }
        if let Some(p) = &record.publication {
            if !p.complete()
                || !p.report(&record)?.for_current_configuration
                || record.checked.as_ref() != Some(&previous)
            {
                return Err(Error::PublicationRecovery);
            }
        }
        if run.as_ref().is_some_and(|r| !r.for_current_configuration) {
            return Err(Error::RunConflict);
        }
        record.retain_probe_configuration()?;
        record.input.settlement_policy = plan.platform_policy;
        record.input.validate()?;
        let next = record.binding()?;
        if let Some(publication) = &mut record.publication {
            publication.rebind_settlement(&previous, next.clone())?;
        }
        if record.checked.is_some() {
            record.checked = Some(next);
        }
        record.next(plan.revision)?;
        if let Some(run) = &run {
            record.retired_run = Some(run.plan.plan_digest.clone());
        }
        record.validate()?;
        if plan.published {
            // Validate policy, payout, membership, exact slot revisions and
            // monotonic canonical evidence before touching the running child.
            let (_, offers) = rates::current(&record, peer, timeout_ms)
                .await
                .map_err(|_| Error::SettlementUnavailable)?;
            if offers != record.input.offers {
                return Err(Error::RatesChanged);
            }
        }
        if let Some(run) = &run {
            run::retire(
                &guard,
                &record,
                &self.directory,
                &run.plan,
                host.ok_or(Error::RunUnavailable)?,
            )
            .await?;
        }
        guard.write(&record)?;
        review(&record, None)
    }
}
