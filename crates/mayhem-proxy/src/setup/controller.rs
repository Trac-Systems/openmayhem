//! CLI-only disaster recovery. Preserve the old directory and signed records,
//! require independent evidence of stopped work, and fence the retired Run
//! through the existing canonical membership update before serving again.
use super::*;
use crate::{
    attempts,
    capacity::probes::{Budget, RecoveryHold},
    financial::Client,
};
use ed25519_dalek::SigningKey;
use serde_json::json;
use std::time::Duration;

const MAX_TERMS: usize = 256;

/// An operator-reviewed list of lookup keys, never proof of settlement.
/// Include purchases missing from the snapshot, including independent buyers.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerInventory {
    pub schema_version: u32,
    pub provider_pubkey: Digest,
    pub market_id: Digest,
    pub membership_revision: u64,
    pub accepted_terms: Vec<Digest>,
}
impl ControllerInventory {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = private_file(path, 64 * 1024).map_err(|_| Error::Protection)?;
        serde_json::from_slice(&bytes)
            .map_err(|_| Error::Recovery("invalid private reservation inventory"))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Generation {
    source: PathBuf,
    id: Digest,
    review: Digest,
}

impl Generation {
    fn path(&self) -> Result<PathBuf> {
        Ok(self
            .source
            .parent()
            .ok_or(Error::Protection)?
            .join(format!("controller-{}", self.id.as_str()))
            .join("capacity.redb"))
    }
    pub(super) fn bind(&self, probe: &mut ProbePlan, scope: &ProbeScope) -> Result<()> {
        require(probe.scope.capacity_file == self.source && scope.capacity_file == self.path()?)?;
        probe.scope.capacity_file = scope.capacity_file.clone();
        require(probe.scope == *scope)
    }
}

#[derive(Serialize)]
pub struct ControllerReview {
    pub provider_pubkey: Digest,
    pub market_id: String,
    pub previous_membership_revision: u64,
    pub served_context: u32,
    pub previous_run: Digest,
    pub journal_generation: Option<u64>,
    pub unfinished_local: usize,
    pub closed_reservations: usize,
    pub monitoring_observed_ms: Option<u64>,
    pub observed_probe_pending: bool,
    pub minimum_known_attempts: u64,
    pub minimum_known_cost_microusd: u64,
    pub withheld: RecoveryHold,
    pub original_budget: Budget,
    pub proposed_budget: Budget,
    pub review_data_handling_again: bool,
    pub publication: PublicationPlan,
    pub acceptance_digest: Digest,
}

fn missing(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

struct Usage {
    at: Option<u64>,
    pending: bool,
    attempts: u64,
    cost: u64,
    hold: RecoveryHold,
    next: Budget,
}

fn usage(
    record: &Record,
    plan: &RunPlan,
    directory: &Path,
    scope: &ProbeScope,
    grant: u64,
) -> Result<Usage> {
    let budget = &plan.probe_budget;
    let known = record
        .probe
        .as_ref()
        .and_then(|p| p.reservation_intent.as_ref())
        .map_or(1, |i| i.expected_used_attempts.saturating_add(1));
    let sample = monitoring::recovery_sample(directory, &plan.config_digest, &scope.route)?;
    let (at, pending, attempts, cost) = match sample {
        Some((ms, a)) => {
            if a.max_attempts != budget.max_attempts
                || a.max_cost_microusd != budget.max_cost_microusd
                || a.per_attempt_cost_microusd != budget.per_attempt_cost_microusd
                || a.renew_every_seconds != budget.renew_every_seconds
                || a.used_attempts < known
                || a.allocated_cost_microusd > budget.max_cost_microusd
                || a.used_attempts.checked_mul(a.per_attempt_cost_microusd)
                    != Some(a.allocated_cost_microusd)
            {
                return Err(Error::Recovery(
                    "monitoring evidence conflicts with the retained probe or budget",
                ));
            }
            (
                Some(ms),
                a.outstanding_probe,
                a.used_attempts,
                a.allocated_cost_microusd,
            )
        }
        None => (
            None,
            false,
            known,
            known
                .checked_mul(budget.per_attempt_cost_microusd)
                .ok_or(Error::ProbeLimit)?,
        ),
    };
    let hold = RecoveryHold {
        attempts: budget.max_attempts.saturating_sub(attempts),
        cost_microusd: budget
            .max_cost_microusd
            .checked_sub(cost)
            .ok_or(Error::ProbeLimit)?,
    };
    if grant == 0 && (budget.renew_every_seconds.is_none() || budget.per_attempt_cost_microusd != 0)
    {
        return Err(Error::Recovery("the unverified part of the old grant is unavailable. Preview an explicit additional probe allowance with --new-probes"));
    }
    let mut next = budget.clone();
    if grant > 0 {
        next.max_attempts = attempts
            .max(budget.max_attempts)
            .checked_add(grant)
            .ok_or(Error::ProbeLimit)?;
        next.max_cost_microusd = budget
            .max_cost_microusd
            .checked_add(
                grant
                    .checked_mul(budget.per_attempt_cost_microusd)
                    .ok_or(Error::ProbeLimit)?,
            )
            .ok_or(Error::ProbeLimit)?;
    }
    Ok(Usage {
        at,
        pending,
        attempts,
        cost,
        hold,
        next,
    })
}

async fn stopped(host: &dyn RunLifecycle, launch: &LaunchBinding) -> Result<()> {
    let v = host.inspect(launch).await?;
    v.validate(launch)?;
    if v.state == "missing"
        || (v.state == "matched"
            && v.lifecycle
                .is_some_and(|p| !p.running && !p.restart_pending && p.pid.is_none()))
    {
        return Ok(());
    }
    Err(Error::Recovery("stop the original supervised controller and automatic restarts. A conflicting child must be reconciled separately"))
}

async fn closures(record: &Record, peer: &str, terms: &BTreeSet<Digest>) -> Result<()> {
    let client = Client::new(
        peer,
        record.input.network.clone(),
        record.input.provider_pubkey.as_str().into(),
        1,
    )
    .map_err(|_| Error::Invalid)?;
    let m = &record.input.membership;
    tokio::time::timeout(Duration::from_secs(90),async {
        for digest in terms {
            client.controller_closure(digest,&m.market_id,m.revision).await.map_err(|_|
                Error::Recovery("a reservation is open, missing, mismatched or unverifiable. Reconcile it with the original buyer before recovery"))?;
        }
        Ok(())
    }).await.map_err(|_|Error::Recovery("timed out verifying reservation closures"))?
}

impl Store {
    /// An acceptance requires the operator's independent confirmation that
    /// the original controller and upstream work have stopped, credentials are
    /// controlled, and the inventory covers all gaps in the retained journal.
    pub async fn recover_controller(
        &self,
        config: &FlowConfig,
        inventory: &ControllerInventory,
        new_probes: u64,
        accept: Option<&Digest>,
        key: &SigningKey,
        host: &dyn RunLifecycle,
    ) -> Result<ControllerReview> {
        let guard = store::Guard::open(&self.directory)?;
        let mut record = guard.read()?.ok_or(Error::Missing)?;
        let identity = run::identity(&record)?;
        crate::signing::Authority::from_unlocked_wallet(key.clone(), identity.clone()).map_err(
            |_| Error::Recovery("the unlocked wallet does not match the retained provider"),
        )?;
        require(
            self.directory == config.directory
                && record.input.network == config.profile.network
                && record.input.provider_pubkey == config.profile.provider_pubkey
                && record.context_from.is_none(),
        )?;
        let original = run::inspect_locked(&guard, &record)?
            .filter(|r| r.for_current_configuration)
            .ok_or(Error::Recovery(
                "restore the original published draft, Run and pinned configuration first",
            ))?
            .plan;
        let m = &record.input.membership;
        if inventory.schema_version != 1
            || inventory.provider_pubkey != record.input.provider_pubkey
            || inventory.market_id.as_str() != m.market_id
            || inventory.membership_revision != m.revision
            || inventory.accepted_terms.len() > MAX_TERMS
        {
            return Err(Error::Recovery("the inventory must identify this provider, market and revision with at most 256 reservation digests"));
        }
        let peer = config.peer_rpc.as_deref().ok_or(Error::RunUnavailable)?;
        let mut probe =
            ProbePlan::load(config.probe_plan.as_deref().ok_or(Error::RunPrerequisite)?)?;
        probe.scope.canonicalize()?;
        let template =
            RunTemplate::load(&config.run.as_ref().ok_or(Error::RunUnavailable)?.template)?;
        let (candidate, check) = run::reconstruct(
            &record,
            original.data_handling.clone(),
            template,
            probe.clone(),
            peer,
            &self.directory,
            host,
            true,
        )?;
        run::check_candidate(&guard, &record, candidate, &original)?;
        require(
            check.launch.authority_digest == original.launch.authority_digest
                && check.launch.child_name == original.launch.child_name
                && check.probe_budget == original.probe_budget,
        )?;
        stopped(host, &original.launch).await?;
        let scope = record
            .probe_scope
            .as_ref()
            .ok_or(Error::RunPrerequisite)?
            .clone();
        let directory = scope.capacity_file.parent().ok_or(Error::Protection)?;
        let history = directory.join(format!("route-{}.redb", scope.route.as_str()));
        let mut terms = inventory
            .accepted_terms
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        require(terms.len() == inventory.accepted_terms.len())?;
        let (generation, unfinished) = if missing(&history) {
            (None, BTreeSet::new())
        } else {
            let market = m.market_id.clone();
            let (g, ids) = tokio::task::spawn_blocking(move || {
                attempts::controller::unfinished(&history, &identity, &market, MAX_TERMS)
            })
            .await
            .map_err(|_| Error::Storage)?
            .map_err(|_| {
                Error::Recovery(
                    "could not validate the private route journal or its bounded unfinished index",
                )
            })?;
            (Some(g), ids)
        };
        terms.extend(unfinished.iter().cloned());
        require(terms.len() <= MAX_TERMS)?;
        let u = usage(&record, &original, directory, &scope, new_probes)?;
        let grant = allowance::recovery_grant(&record, &probe, u.next.clone())?;
        closures(&record, peer, &terms).await?;
        let context = m.served_context;
        let revision = m.revision;
        let next = context::derive(&record, context, peer, config.timeout_ms).await?;
        let before = record.binding()?;
        record.input = next;
        record.context_from = Some(context);
        record.checked = Some(record.binding()?);
        let publication = record.publication_plan(false)?;
        let declarations = guard
            .read_json::<serde_json::Value>("wizard-declaration-signed.json")?
            .is_some();
        let digest = run::digest(
            "mayhem/proxy/controller-recovery/v1",
            &json!({
                "draft":record.id,"revision":record.revision,"before":before,"plan":original.plan_digest,
                "publication":publication,"peer":peer,"generation":generation,"unfinished":unfinished,
                "inventory":inventory,"sample":u.at,"pending":u.pending,"known":[u.attempts,u.cost],
                "hold":u.hold,"approved":u.next,"declarations":declarations,
                "requires":["old_controller_retired","no_upstream_work","complete_buyer_inventory"]
            }),
        )?;
        let review = ControllerReview {
            provider_pubkey: inventory.provider_pubkey.clone(),
            market_id: inventory.market_id.as_str().into(),
            previous_membership_revision: revision,
            served_context: context,
            previous_run: original.plan_digest.clone(),
            journal_generation: generation,
            unfinished_local: unfinished.len(),
            closed_reservations: terms.len(),
            monitoring_observed_ms: u.at,
            observed_probe_pending: u.pending,
            minimum_known_attempts: u.attempts,
            minimum_known_cost_microusd: u.cost,
            withheld: u.hold,
            original_budget: original.probe_budget.clone(),
            proposed_budget: u.next,
            review_data_handling_again: declarations,
            publication,
            acceptance_digest: digest.clone(),
        };
        let Some(expected) = accept else {
            return Ok(review);
        };
        if expected != &digest {
            return Err(Error::Conflict);
        }
        stopped(host, &original.launch).await?;
        require(missing(&scope.capacity_file))?;
        guard.write_json(
            &format!("wizard-before-recovery-{}.json", digest.as_str()),
            "wizard-before-recovery.next",
            &guard.read()?.ok_or(Error::Missing)?,
        )?;
        let next_generation = Generation::new(probe.scope.capacity_file.clone(), digest.clone())?;
        let mut new_scope = scope;
        new_scope.capacity_file = next_generation.path()?;
        record.controller_recovery = Some(next_generation);
        record.probe_allowance = Some(grant);
        record.probe_scope = Some(new_scope.clone());
        record.probe = None;
        record.retired_run = Some(original.plan_digest.clone());
        record.next(record.revision)?;
        record.validate()?;
        run::retire(&guard, &record, &self.directory, &original, host).await?;
        // Never install over an old authority. An interruption before the
        // atomic draft commit leaves only an unreferenced private generation.
        seed(&new_scope, &record, &review)?;
        guard.write_json(
            &format!("wizard-recovery-{}.json", digest.as_str()),
            "wizard-recovery.next",
            &json!({"review":review,"terms":terms,"operator_confirmed":true}),
        )?;
        guard.write(&record)?;
        Ok(review)
    }
}

impl Generation {
    fn new(source: PathBuf, review: Digest) -> Result<Self> {
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(|_| Error::Storage)?;
        Ok(Self {
            source,
            id: Digest::hash("mayhem/proxy/replacement-directory/v1", &[&random]),
            review,
        })
    }
}
fn seed(scope: &ProbeScope, record: &Record, review: &ControllerReview) -> Result<()> {
    let dir = scope.capacity_file.parent().ok_or(Error::Protection)?;
    require(missing(dir))?;
    crate::managed::private_dir(dir).map_err(|_| Error::Protection)?;
    let cap = scope.open(record, false)?;
    cap.configure_group(scope.connection_group.clone(), scope.connection_ceiling)
        .map_err(|_| Error::ProbeCapacity)?;
    cap.seed_recovered_budget(
        &scope.connection_group,
        review.proposed_budget.clone(),
        review.minimum_known_attempts,
        review.minimum_known_cost_microusd,
        review.withheld.clone(),
    )
    .map_err(|_| Error::ProbeCapacity)?;
    drop(cap);
    #[cfg(unix)]
    for p in [dir, dir.parent().ok_or(Error::Protection)?] {
        std::fs::File::open(p)
            .and_then(|f| f.sync_all())
            .map_err(|_| Error::Storage)?;
    }
    Ok(())
}
