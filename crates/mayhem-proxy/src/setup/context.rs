//! Change one published membership without moving markets or collecting admission.
//! Keep the prior signed plan until the normal publisher journals its replacement.
use super::*;
use crate::discovery::{DiscoveryClient, Query, QueryBinding};
use mayhem_proto::proxy::PROXY_MAX_SAFE_INTEGER;
use serde_json::json;
use std::{collections::BTreeMap, time::Duration};

#[derive(Serialize)]
pub struct ContextReview {
    pub provider_pubkey: Digest,
    pub market_id: String,
    pub revision: u64,
    pub previous_context: u32,
    pub served_context: u32,
    pub previous_offers: Vec<ProxyOffer>,
    pub publication: Option<PublicationPlan>,
    pub controller_to_retire: Option<String>,
    pub review_data_handling_again: bool,
    pub acceptance_digest: Digest,
}

fn successor(value: u64) -> Result<u64> {
    value
        .checked_add(1)
        .filter(|v| *v <= PROXY_MAX_SAFE_INTEGER)
        .ok_or(Error::Invalid)
}

// Rebuild the previous input only from this draft's own confirmed operations.
// The original binding also covers the private connection, adapter and settlement.
// This lets a preview-only context edit be recovered without importing a profile.
fn restore(record: &mut Record) -> Result<()> {
    let saved = record
        .publication
        .as_ref()
        .ok_or(Error::Context("publish the original setup first"))?;
    if !saved.complete() {
        return Err(Error::PublicationRecovery);
    }
    if record.context_from.is_none() && !saved.report(record)?.for_current_configuration {
        return Err(Error::Context(
            "the local draft has unpublished changes. Restore its published configuration first",
        ));
    }
    let ops = &saved.plan().operations;
    let input = &mut record.input;
    input.sequence = ops[0].sequence;
    input.offers = ops
        .iter()
        .filter_map(|op| match &op.action {
            ProxyAction::SetOffer { offer } => Some(offer.clone()),
            _ => None,
        })
        .collect();
    match &ops
        .iter()
        .find(|op| !matches!(op.action, ProxyAction::WithdrawOffer { .. }))
        .ok_or(Error::Invalid)?
        .action
    {
        ProxyAction::CreateMarket { membership, .. }
        | ProxyAction::JoinMarket { membership }
        | ProxyAction::UpdateMembership { membership } => input.membership = membership.clone(),
        ProxyAction::SetOffer { offer } => {
            input.membership.revision = offer.membership_revision;
            if let Some(old) = record.context_from {
                input.membership.served_context = old;
            }
        }
        _ => return Err(Error::Invalid),
    }
    record.context_from = None;
    input.validate()?;
    if !saved.report(record)?.for_current_configuration {
        return Err(Error::Context(
            "use the original published draft, connection and settlement configuration",
        ));
    }
    record.checked = Some(record.binding()?);
    Ok(())
}

// The provider sequence and current rates come from authenticated offer reads.
// Read only this endpoint and this provider's slots in this market, including
// retired revisions. A historical slot is never reused at revision one.
pub(super) async fn derive(
    record: &Record,
    tokens: u32,
    peer: &str,
    timeout_ms: u64,
) -> Result<Input> {
    let timeout = Duration::from_millis(timeout_ms);
    tokio::time::timeout(timeout, async {
        let (sequence, offers, proof) = rates::snapshot(record, peer, timeout_ms).await?;
        if offers != record.input.offers {
            return Err(Error::RatesChanged);
        }
        let mut next = record.input.clone();
        let m = &mut next.membership;
        let endpoint = &m.endpoints[0];
        let client = DiscoveryClient::with_timeout(peer, next.network.clone(), timeout)
            .map_err(|_| Error::Invalid)?;
        let policy = client
            .select(&Query {
                binding: QueryBinding {
                    kind: "endpoints".into(),
                    filter: BTreeMap::new(),
                    lookup: Some(endpoint.contract_hash.clone()),
                    limit: 1,
                },
                cursor: None,
                since: None,
            })
            .await
            .map_err(|_| Error::RatesUnavailable)?;
        require(policy.proof.follows(&proof))?;
        let value = &policy
            .entries
            .first()
            .ok_or(Error::Context("endpoint policy missing"))?
            .value;
        let bracket = format!("ctx{tokens}");
        // Reissuing an unchanged membership must preserve every exact,
        // policy-approved slot ID. Older markets may use non-numeric names.
        let preserve = tokens == m.served_context;
        if value["enabled"] != true
            || value["endpoint"] != json!(endpoint.endpoint)
            || tokens == 0
            || tokens as u64 > value["max_context"].as_u64().unwrap_or(0)
            || !value["ctx_brackets"]
                .as_array()
                .is_some_and(|v| if preserve {
                    offers.iter().all(|o|v.contains(&json!(o.ctx_bracket)))
                } else {
                    v.contains(&json!(bracket))
                })
        {
            return Err(Error::Context(
                "the endpoint policy does not allow this context bracket",
            ));
        }
        let page = client
            .select(&Query {
                binding: QueryBinding {
                    kind: "offers".into(),
                    filter: BTreeMap::from([
                        ("provider_pubkey".into(), m.provider_pubkey.clone()),
                        ("market_id".into(), m.market_id.clone()),
                    ]),
                    lookup: None,
                    limit: 16,
                },
                cursor: None,
                since: None,
            })
            .await
            .map_err(|_| Error::RatesUnavailable)?;
        require(page.proof.follows(&policy.proof))?;
        if page.truncated {
            return Err(Error::Context(
                "cannot verify all slots in one bounded membership read",
            ));
        }
        let mut revisions = BTreeMap::new();
        let mut active = Vec::new();
        for row in &page.entries {
            let item = &row.value;
            let offer: ProxyOffer =
                serde_json::from_value(item["offer"].clone()).map_err(|_| Error::Invalid)?;
            let high_water = item["revision"].as_u64().ok_or(Error::Invalid)?;
            let slot = offer.slot_id().map_err(|_| Error::Invalid)?;
            require(revisions.insert(slot.clone(), high_water).is_none())?;
            if item["active"] == true {
                require(high_water == offer.revision && offer.membership_revision == m.revision)?;
                // A retained bracket must advance once for withdrawal and
                // again when reissued against the new membership.
                revisions.insert(slot, successor(high_water)?);
                active.push(offer);
            }
        }
        if active.len() != offers.len() || !offers.iter().all(|o| active.contains(o)) {
            return Err(Error::Context("the active offers differ from this setup. Reconcile all slots before changing membership"));
        }
        let old = format!("ctx{}", m.served_context);
        if !preserve && !offers.iter().any(|o| o.ctx_bracket == old) {
            return Err(Error::Context(
                "expected a ctxN offer matching the published served context",
            ));
        }
        next.sequence = sequence;
        m.revision = successor(m.revision)?;
        m.served_context = tokens;
        next.offers = offers;
        for offer in &mut next.offers {
            offer.membership_revision = m.revision;
            if !preserve && offer.ctx_bracket == old {
                offer.ctx_bracket = bracket.clone();
            } else if !preserve && !offer
                .ctx_bracket
                .strip_prefix("ctx")
                .and_then(|v| v.parse::<u32>().ok())
                .is_some_and(|n| n < tokens)
            {
                return Err(Error::Context(
                    "another offer would conflict with the new context",
                ));
            }
            let slot = offer.slot_id().map_err(|_| Error::Invalid)?;
            offer.revision = successor(*revisions.entry(slot).or_insert(0))?;
        }
        // Never retire a controller when a new slot would exceed the public
        // mainnet registry's sixteen-slot membership limit.
        if revisions.len() > 16 {
            return Err(Error::Context("membership slot limit exceeded"));
        }
        next.validate()?;
        Ok(next)
    }).await.map_err(|_| Error::RatesUnavailable)?
}

// Recheck before the first signed write. Once submitted, exact journal recovery
// takes over, including when the old offer is no longer active.
pub(super) async fn recheck(record: &mut Record, peer: &str, timeout_ms: u64) -> Result<()> {
    if record.review()?.probe_status != "protocol_validated" {
        return Err(Error::Context(
            "run a fresh probe (p) for this context before publishing",
        ));
    }
    let original = record.input.clone();
    let from = record.context_from;
    let binding = record.binding()?;
    restore(record)?;
    record.input = derive(record, original.membership.served_context, peer, timeout_ms).await?;
    if record.binding()? != binding {
        return Err(Error::Context(
            "the reviewed offers or sequence changed. Review setup context again",
        ));
    }
    record.input = original;
    record.context_from = from;
    record.checked = Some(binding);
    Ok(())
}

impl Store {
    /// A preview has no side effects. An accepted preview retires only the
    /// matching Run and saves a checked draft. No signature, payment or probe.
    pub async fn change_context(
        &self,
        config: &FlowConfig,
        tokens: u32,
        accept: Option<&Digest>,
        host: Option<&dyn RunLifecycle>,
    ) -> Result<ContextReview> {
        let guard = store::Guard::open(&self.directory)?;
        let mut record = guard.read()?.ok_or(Error::Missing)?;
        require(
            self.directory == config.directory
                && record.input.network == config.profile.network
                && record.input.provider_pubkey == config.profile.provider_pubkey,
        )?;
        if record.review()?.probe_status == "recovery_required" {
            return Err(Error::ProbeRecovery);
        }
        // A recovery with the same context must still fence the missing Run.
        // Never allow "cancel context" to revive its old membership.
        if record.context_from == Some(record.input.membership.served_context) {
            return Err(Error::Recovery(
                "complete the controller replacement in the wizard first",
            ));
        }
        let pending = record.context_from.is_some();
        let before = record.binding()?;
        restore(&mut record)?;
        let peer = config.peer_rpc.as_deref().ok_or(Error::RunUnavailable)?;
        let run = run::inspect_locked(&guard, &record)?;
        if run.as_ref().is_some_and(|r| !r.for_current_configuration) {
            return Err(Error::RunConflict);
        }
        let previous_context = record.input.membership.served_context;
        let previous_offers = record.input.offers.clone();
        let revision = record.revision;
        let next = if tokens == previous_context {
            if !pending {
                return Err(Error::Context("already published at this context"));
            }
            None
        } else {
            Some(derive(&record, tokens, peer, config.timeout_ms).await?)
        };
        if next.is_some() && config.probe_plan.is_none() {
            return Err(Error::Context(
                "the original setup needs a probe plan to verify the new context",
            ));
        }
        let original = record.input.clone();
        if let Some(input) = next {
            record.input = input;
            record.context_from = Some(previous_context);
        }
        record.checked = Some(record.binding()?);
        let publication = if record.context_from.is_some() {
            Some(record.publication_plan(false)?)
        } else {
            None
        };
        let declarations = guard
            .read_json::<serde_json::Value>("wizard-declaration-signed.json")?
            .is_some();
        let acceptance_digest = run::digest(
            "mayhem/proxy/setup-context-review/v1",
            &json!({"draft":record.id, "revision":revision, "before":before,
                "after":record.binding()?, "peer":peer, "declarations":declarations,
                "run":run.as_ref().map(|r|&r.plan.plan_digest)}),
        )?;
        let review = ContextReview {
            provider_pubkey: record.input.provider_pubkey.clone(),
            market_id: record.input.membership.market_id.clone(),
            revision,
            previous_context,
            served_context: tokens,
            previous_offers,
            publication,
            controller_to_retire: run.as_ref().map(|r| r.plan.launch.child_name.clone()),
            review_data_handling_again: declarations,
            acceptance_digest,
        };
        let Some(expected) = accept else {
            return Ok(review);
        };
        if expected != &review.acceptance_digest {
            return Err(Error::Conflict);
        }
        if let Some(old) = &run {
            let host = host.ok_or(Error::RunUnavailable)?;
            let settings = config.run.as_ref().ok_or(Error::RunUnavailable)?;
            let probe =
                ProbePlan::load(config.probe_plan.as_deref().ok_or(Error::RunPrerequisite)?)?;
            let candidate = std::mem::replace(&mut record.input, original);
            record.checked = Some(record.binding()?);
            let (current, _) = run::build(
                &record,
                old.plan.data_handling.clone(),
                RunTemplate::load(&settings.template)?,
                probe,
                peer,
                &self.directory,
                host,
            )?;
            run::check_candidate(&guard, &record, current, &old.plan)?;
            record.input = candidate;
            record.checked = Some(record.binding()?);
            record.retired_run = Some(old.plan.plan_digest.clone());
        }
        record.next(revision)?;
        record.validate()?;
        if let Some(old) = &run {
            run::retire(
                &guard,
                &record,
                &self.directory,
                &old.plan,
                host.ok_or(Error::RunUnavailable)?,
            )
            .await?;
        }
        guard.write(&record)?;
        Ok(review)
    }
}
