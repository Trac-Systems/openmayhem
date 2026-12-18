//! Local monitoring consent for an existing Run's ceilings and renewal cadence.
//! A grant preserves the probe, route, cost per attempt, usage counters,
//! pending work, publication and financial terms.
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
pub(super) fn recovery_grant(
    record: &Record,
    probe: &ProbePlan,
    approved: Budget,
) -> Result<Grant> {
    check_bounds(&probe.budget, &approved)?;
    Ok(Grant {
        binding: binding(record, probe)?,
        approved,
    })
}

pub(super) fn apply(record: &Record, probe: &mut ProbePlan) -> Result<()> {
    if let Some(grant) = &record.probe_allowance {
        if grant.binding != binding(record, probe)?
            || grant.approved.per_attempt_cost_microusd != probe.budget.per_attempt_cost_microusd
        {
            return Err(Error::RunConflict);
        }
        check_bounds(&probe.budget, &grant.approved)?;
        probe.budget = grant.approved.clone();
    }
    if let Some(generation) = &record.controller_recovery {
        generation.bind(probe, record.probe_scope.as_ref().ok_or(Error::Invalid)?)?;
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

fn check_bounds(current: &Budget, next: &Budget) -> Result<()> {
    require(next.valid_renewal())?;
    if next.max_attempts > PROXY_MAX_SAFE_INTEGER
        || next.max_cost_microusd > PROXY_MAX_SAFE_INTEGER
        || next.max_attempts < current.max_attempts
        || next.max_cost_microusd < current.max_cost_microusd
        || next.per_attempt_cost_microusd != current.per_attempt_cost_microusd
    {
        return Err(Error::ProbeLimit);
    }
    Ok(())
}

fn check_change(current: &Budget, next: &Budget) -> Result<()> {
    check_bounds(current, next)?;
    let affordable = |budget: &Budget| {
        budget
            .max_cost_microusd
            .checked_div(budget.per_attempt_cost_microusd)
            .unwrap_or(u64::MAX)
    };
    let cadence_changed = next.renew_every_seconds != current.renew_every_seconds;
    let burst_grows =
        next.max_attempts.min(affordable(next)) > current.max_attempts.min(affordable(current));
    let recurring_cost_grows =
        next.renew_every_seconds.is_some() && affordable(next) > affordable(current);
    if !(cadence_changed || burst_grows || recurring_cost_grows) {
        return Err(Error::ProbeLimit);
    }
    Ok(())
}

fn proposed_budget(
    current: &Budget,
    attempts: Option<u64>,
    cost: Option<u64>,
    renewal: Option<u64>,
    recovery_probes_enabled: bool,
) -> Result<Option<Budget>> {
    if attempts.is_none() && cost.is_none() && renewal.is_none() {
        return Ok(None);
    }
    require(recovery_probes_enabled)?;
    let proposed = Budget {
        max_attempts: attempts.unwrap_or(current.max_attempts),
        max_cost_microusd: cost.unwrap_or(current.max_cost_microusd),
        per_attempt_cost_microusd: current.per_attempt_cost_microusd,
        renew_every_seconds: match renewal {
            None => current.renew_every_seconds,
            Some(0) => None,
            Some(seconds) => Some(seconds),
        },
    };
    check_change(current, &proposed)?;
    Ok(Some(proposed))
}

fn acceptance_digest(
    draft: &Digest,
    revision: u64,
    plan: &Digest,
    current: &Budget,
    proposed: &Budget,
) -> Result<Digest> {
    run::digest(
        "mayhem/proxy/monitoring-increase/v1",
        &json!({"draft": draft, "revision": revision, "run": plan, "current": current, "proposed": proposed}),
    )
}

fn review(
    record: &Record,
    run: &RunReport,
    attempts: Option<u64>,
    cost: Option<u64>,
    renewal: Option<u64>,
) -> Result<ProbeBudgetReview> {
    if !run.for_current_configuration || record.input.connection()? != record.connection {
        return Err(Error::RunConflict);
    }
    let current = &run.plan.probe_budget;
    let (proposed, acceptance_digest) = match proposed_budget(
        current,
        attempts,
        cost,
        renewal,
        run.plan.recovery_probes_enabled,
    )? {
        Some(proposed) => {
            let digest = acceptance_digest(
                &record.id,
                record.revision,
                &run.plan.plan_digest,
                current,
                &proposed,
            )?;
            (proposed, Some(digest))
        }
        None => (current.clone(), None),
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
        self.probe_budget_review_with_renewal(attempts, cost, None)
    }

    /// Omit renewal to preserve the cadence, or pass zero to disable it.
    pub fn probe_budget_review_with_renewal(
        &self,
        attempts: Option<u64>,
        cost: Option<u64>,
        renewal: Option<u64>,
    ) -> Result<ProbeBudgetReview> {
        let guard = store::Guard::open(&self.directory)?;
        let record = guard.read()?.ok_or(Error::Missing)?;
        let run = run::inspect_locked(&guard, &record)?.ok_or(Error::RunPrerequisite)?;
        review(&record, &run, attempts, cost, renewal)
    }

    pub async fn accept_probe_budget(
        &self,
        digest: &Digest,
        attempts: Option<u64>,
        cost: Option<u64>,
        template: RunTemplate,
        probe: ProbePlan,
        peer: &str,
        host: &dyn RunLifecycle,
    ) -> Result<ProbeBudgetReview> {
        self.accept_probe_budget_with_renewal(
            digest, attempts, cost, None, template, probe, peer, host,
        )
        .await
    }

    /// Verify the exact review and the original Run inputs before retiring the
    /// matching child. Omit renewal to preserve the cadence, or pass zero to disable it.
    pub async fn accept_probe_budget_with_renewal(
        &self,
        digest: &Digest,
        attempts: Option<u64>,
        cost: Option<u64>,
        renewal: Option<u64>,
        template: RunTemplate,
        mut probe: ProbePlan,
        peer: &str,
        host: &dyn RunLifecycle,
    ) -> Result<ProbeBudgetReview> {
        let guard = store::Guard::open(&self.directory)?;
        let mut record = guard.read()?.ok_or(Error::Missing)?;
        let old = run::inspect_locked(&guard, &record)?.ok_or(Error::RunPrerequisite)?;
        let change = review(&record, &old, attempts, cost, renewal)?;
        if change.acceptance_digest.as_ref() != Some(digest) {
            return Err(Error::Conflict);
        }
        probe.scope.canonicalize()?;
        let grant = if probe.budget == change.proposed {
            None
        } else {
            Some(Grant {
                binding: binding(&record, &probe)?,
                approved: change.proposed.clone(),
            })
        };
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
        record.probe_allowance = grant;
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
            renew_every_seconds: None,
        };
        let mut new = Budget {
            max_attempts: 100,
            ..old.clone()
        };
        assert!(check_change(&old, &new).is_ok());
        assert!(check_change(&old, &old).is_err());
        new.max_cost_microusd = 100;
        new.per_attempt_cost_microusd = 1;
        assert!(check_change(&old, &new).is_err());
    }

    fn metered_budget() -> Budget {
        Budget {
            max_attempts: 5,
            max_cost_microusd: 50,
            per_attempt_cost_microusd: 10,
            renew_every_seconds: None,
        }
    }

    #[test]
    fn renewal_can_be_reviewed_at_the_same_ceilings_only_with_recovery_enabled() {
        let current = metered_budget();
        assert!(proposed_budget(&current, None, None, None, false)
            .unwrap()
            .is_none());
        assert!(proposed_budget(&current, None, None, Some(30), false).is_err());

        for seconds in [15, 30, 86_400] {
            let proposed = proposed_budget(&current, None, None, Some(seconds), true)
                .unwrap()
                .unwrap();
            assert_eq!(
                proposed,
                Budget {
                    renew_every_seconds: Some(seconds),
                    ..current.clone()
                }
            );
        }
        for seconds in [1, 14, 86_401, u64::MAX] {
            assert!(proposed_budget(&current, None, None, Some(seconds), true).is_err());
        }
        assert!(proposed_budget(&current, Some(4), None, Some(30), true).is_err());
        assert!(proposed_budget(&current, None, Some(49), Some(30), true).is_err());
    }

    #[test]
    fn recurring_cost_cap_can_increase_and_disable_preserves_raised_cap() {
        let initial = metered_budget();
        let recurring = proposed_budget(&initial, None, None, Some(30), true)
            .unwrap()
            .unwrap();
        assert!(proposed_budget(&recurring, None, Some(59), None, true).is_err());
        let raised = proposed_budget(&recurring, None, Some(60), None, true)
            .unwrap()
            .unwrap();
        assert_eq!(raised.renew_every_seconds, Some(30));
        let disabled = proposed_budget(&raised, None, None, Some(0), true)
            .unwrap()
            .unwrap();
        assert_eq!(disabled.max_attempts, initial.max_attempts);
        assert_eq!(disabled.max_cost_microusd, 60);
        assert_eq!(disabled.renew_every_seconds, None);
        assert!(check_bounds(&initial, &disabled).is_ok());
    }

    #[test]
    fn consent_digest_binds_renewal_and_preserves_legacy_digest() {
        let draft = Digest::hash("draft", &[]);
        let plan = Digest::hash("plan", &[]);
        let current = metered_budget();
        let next = proposed_budget(&current, Some(6), Some(60), None, true)
            .unwrap()
            .unwrap();
        let legacy = run::digest(
            "mayhem/proxy/monitoring-increase/v1",
            &json!({
                "draft": draft, "revision": 4, "run": plan,
                "current": {"max_attempts": 5, "max_cost_microusd": 50, "per_attempt_cost_microusd": 10},
                "proposed": {"max_attempts": 6, "max_cost_microusd": 60, "per_attempt_cost_microusd": 10},
            }),
        )
        .unwrap();
        assert_eq!(
            acceptance_digest(&draft, 4, &plan, &current, &next).unwrap(),
            legacy
        );

        let digest_for = |seconds| {
            let proposed = proposed_budget(&current, Some(6), Some(60), Some(seconds), true)
                .unwrap()
                .unwrap();
            acceptance_digest(&draft, 4, &plan, &current, &proposed).unwrap()
        };
        assert_ne!(digest_for(30), legacy);
        assert_ne!(digest_for(30), digest_for(60));
    }
}
