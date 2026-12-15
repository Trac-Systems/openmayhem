//! Local monitoring consent. A grant changes only the two cumulative ceilings
//! on an existing Run. It cannot change the probe, route, cost per attempt,
//! usage counters, pending work, publication or financial terms.
use super::*;
use crate::capacity::probes::Budget;
use mayhem_proto::proxy::PROXY_MAX_SAFE_INTEGER;
use serde_json::json;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    binding: Digest,
    approved: Budget,
}

fn binding(record: &Record, probe: &ProbePlan) -> Result<Digest> {
    run::digest(
        "mayhem/proxy/monitoring-source/v1",
        &json!({
            "draft":record.id, "connection":record.connection,
            "adapter":record.input.adapter, "probe":probe,
        }),
    )
}
pub(super) fn apply(record: &Record, probe: &mut ProbePlan) -> Result<()> {
    if let Some(grant) = &record.probe_allowance {
        if grant.binding != binding(record, probe)?
            || grant.approved.per_attempt_cost_microusd != probe.budget.per_attempt_cost_microusd
        {
            return Err(Error::RunConflict);
        }
        check_increase(&probe.budget, &grant.approved)?;
        probe.budget = grant.approved.clone();
    }
    Ok(())
}

#[derive(Serialize)]
pub struct ProbeBudgetReview {
    pub provider_pubkey: Digest,
    pub revision: u64,
    pub controller: String,
    pub recovery_probes_enabled: bool,
    pub current: Budget,
    pub proposed: Budget,
    pub acceptance_digest: Option<Digest>,
}
fn check_increase(current: &Budget, next: &Budget) -> Result<()> {
    let count = |b: &Budget| {
        b.max_attempts.min(
            b.max_cost_microusd
                .checked_div(b.per_attempt_cost_microusd)
                .unwrap_or(u64::MAX),
        )
    };
    if next.max_attempts > PROXY_MAX_SAFE_INTEGER
        || next.max_cost_microusd > PROXY_MAX_SAFE_INTEGER
        || next.max_attempts < current.max_attempts
        || next.max_cost_microusd < current.max_cost_microusd
        || next.per_attempt_cost_microusd != current.per_attempt_cost_microusd
        || count(next) <= count(current)
    {
        return Err(Error::ProbeLimit);
    }
    Ok(())
}

fn review(
    record: &Record,
    run: &RunReport,
    attempts: Option<u64>,
    cost: Option<u64>,
) -> Result<ProbeBudgetReview> {
    if !run.for_current_configuration || record.input.connection()? != record.connection {
        return Err(Error::RunConflict);
    }
    let current = &run.plan.probe_budget;
    let proposed = Budget {
        max_attempts: attempts.unwrap_or(current.max_attempts),
        max_cost_microusd: cost.unwrap_or(current.max_cost_microusd),
        per_attempt_cost_microusd: current.per_attempt_cost_microusd,
    };
    let acceptance_digest = if attempts.is_some() || cost.is_some() {
        require(run.plan.recovery_probes_enabled)?;
        check_increase(current, &proposed)?;
        Some(run::digest(
            "mayhem/proxy/monitoring-increase/v1",
            &json!({
                "draft":record.id,"revision":record.revision,"run":run.plan.plan_digest,
                "current":current,"proposed":proposed,
            }),
        )?)
    } else {
        None
    };
    Ok(ProbeBudgetReview {
        provider_pubkey: record.input.provider_pubkey.clone(),
        revision: record.revision,
        controller: run.plan.launch.child_name.clone(),
        recovery_probes_enabled: run.plan.recovery_probes_enabled,
        current: current.clone(),
        proposed,
        acceptance_digest,
    })
}
impl Store {
    pub fn probe_budget_review(
        &self,
        attempts: Option<u64>,
        cost: Option<u64>,
    ) -> Result<ProbeBudgetReview> {
        let guard = store::Guard::open(&self.directory)?;
        let record = guard.read()?.ok_or(Error::Missing)?;
        let run = run::inspect_locked(&guard, &record)?.ok_or(Error::RunPrerequisite)?;
        review(&record, &run, attempts, cost)
    }

    /// Validate the old binding and preflight the replacement using the very
    /// same inputs as Begin Run. Only the matching child may then be retired.
    pub async fn accept_probe_budget(
        &self,
        digest: &Digest,
        attempts: Option<u64>,
        cost: Option<u64>,
        template: RunTemplate,
        mut probe: ProbePlan,
        peer: &str,
        host: &dyn RunLifecycle,
    ) -> Result<ProbeBudgetReview> {
        let guard = store::Guard::open(&self.directory)?;
        let mut record = guard.read()?.ok_or(Error::Missing)?;
        let old = run::inspect_locked(&guard, &record)?.ok_or(Error::RunPrerequisite)?;
        let change = review(&record, &old, attempts, cost)?;
        if change.acceptance_digest.as_ref() != Some(digest) {
            return Err(Error::Conflict);
        }
        probe.scope.canonicalize()?;
        let source = binding(&record, &probe)?;
        let (candidate, _) = run::build(
            &record,
            old.plan.data_handling.clone(),
            template,
            probe,
            peer,
            &self.directory,
            host,
        )?;
        run::check_candidate(&guard, &record, candidate, &old.plan)?;
        record.next(change.revision)?;
        record.probe_allowance = Some(Grant {
            binding: source,
            approved: change.proposed.clone(),
        });
        record.retired_run = Some(old.plan.plan_digest.clone());
        record.validate()?;
        run::retire(&guard, &record, &self.directory, &old.plan, host).await?;
        guard.write(&record)?;
        Ok(change)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_cost_monitoring_needs_more_attempts_and_cannot_switch_to_paid() {
        let old = Budget {
            max_attempts: 5,
            max_cost_microusd: 0,
            per_attempt_cost_microusd: 0,
        };
        let mut new = Budget {
            max_attempts: 100,
            ..old.clone()
        };
        assert!(check_increase(&old, &new).is_ok());
        assert!(check_increase(&old, &old).is_err());
        new.max_cost_microusd = 100;
        new.per_attempt_cost_microusd = 1;
        assert!(check_increase(&old, &new).is_err());
    }
}
