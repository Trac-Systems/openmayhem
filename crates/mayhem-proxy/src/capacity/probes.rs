//! Operator-authorized recovery traffic, separate from purchases and settlement.
//! This owns only durable budget/dispatch/capacity. It neither performs inference
//! nor marks a model healthy. The trusted controller must also obtain a due health
//! recovery observation and validate the exact configured probe before dispatch.
//!
//! An allowance is permission to use the operator's upstream credentials, not a
//! fiat/crypto balance or proof of upstream pricing. Charge the whole declared
//! conservative cost bound at reservation, including cancelled/unknown attempts.
//! Repeated configuration and restarts never replenish that allowance.

use super::*;

const BUDGETS: TableDefinition<&str, &[u8]> = TableDefinition::new("capacity_probe_budgets_v1");
pub(super) const PROBES: TableDefinition<&str, &[u8]> = TableDefinition::new("capacity_probes_v1");
pub(super) const SCOPES: TableDefinition<&str, &str> =
    TableDefinition::new("capacity_probe_groups_v1");

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// Initial cumulative grant. Without explicit renewal this is a hard limit.
    pub max_attempts: u64,
    pub max_cost_microusd: u64,
    /// Operator-approved upper estimate, not a quote supplied by an untrusted API.
    /// Zero is permitted for an explicitly approved no-charge backend.
    pub per_attempt_cost_microusd: u64,
    /// Optional minimum spacing after the grant is used. No unused intervals
    /// accrue and the absolute cost limit always applies. Omit for legacy plans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renew_every_seconds: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetStatus {
    pub policy: Budget,
    pub used_attempts: u64,
    pub allocated_cost_microusd: u64,
    /// Lost-controller recovery preserves observed usage separately. The
    /// unknown part of the old grant never becomes spendable on restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_hold: Option<RecoveryHold>,
    /// One bounded diagnostic record, not an inference history or financial receipt.
    pub last_completed: Option<Completion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_reservation: Option<ReservationTime>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReservationTime {
    utc_ms: u64,
    fence: u64,
    tick_ms: u64,
}
impl ReservationTime {
    fn capture(authority: &Authority) -> Result<Self> {
        let utc_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| Error::Invalid)?
            .as_millis()
            .try_into()
            .map_err(|_| Error::Invalid)?;
        Ok(Self {
            utc_ms,
            fence: authority.fence,
            tick_ms: authority.now()?,
        })
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryHold {
    pub attempts: u64,
    pub cost_microusd: u64,
}

impl Budget {
    pub fn valid_renewal(&self) -> bool {
        self.renew_every_seconds
            .is_none_or(|s| (15..=86_400).contains(&s) && self.max_attempts > 0)
    }
}
impl BudgetStatus {
    fn financial_room(&self) -> u64 {
        let Some(cost) = self
            .policy
            .max_cost_microusd
            .checked_sub(self.allocated_cost_microusd)
            .and_then(|n| {
                n.checked_sub(self.recovery_hold.as_ref().map_or(0, |h| h.cost_microusd))
            })
        else {
            return 0;
        };
        cost.checked_div(self.policy.per_attempt_cost_microusd)
            .unwrap_or(u64::MAX)
            .min(u64::MAX - self.used_attempts)
    }
    fn initial_room(&self) -> u64 {
        self.policy
            .max_attempts
            .saturating_sub(self.used_attempts)
            .saturating_sub(self.recovery_hold.as_ref().map_or(0, |h| h.attempts))
            .min(self.financial_room())
    }
    fn wait_ms(&self, elapsed: Option<u64>) -> Option<u64> {
        if self.initial_room() > 0 || self.financial_room() == 0 || !self.policy.valid_renewal() {
            return None;
        }
        let interval = self.policy.renew_every_seconds? * 1000;
        // A pre-upgrade grant has no recorded time. The explicitly approved
        // transition can issue one probe immediately, never a backlog.
        Some(interval.saturating_sub(elapsed.unwrap_or(interval)))
    }
    /// Read-only estimate for a stopped controller. Only the atomic reservation
    /// can confer dispatch authority.
    pub fn retry_after_ms(&self, now_ms: u64) -> Option<u64> {
        self.wait_ms(
            self.last_reservation
                .map(|v| now_ms.saturating_sub(v.utc_ms)),
        )
    }
    pub fn remaining_at(&self, now_ms: u64) -> u64 {
        self.initial_room()
            .max(u64::from(self.retry_after_ms(now_ms) == Some(0)))
    }
    fn wait_live(&self, now: ReservationTime) -> Option<u64> {
        self.wait_ms(self.last_reservation.map(|v| {
            if v.fence == now.fence {
                now.tick_ms.saturating_sub(v.tick_ms)
            } else {
                now.utc_ms.saturating_sub(v.utc_ms)
            }
        }))
    }
    fn permits(&self, now: ReservationTime) -> bool {
        self.initial_room() > 0 || self.wait_live(now) == Some(0)
    }
    pub(crate) fn live_remaining(&self, authority: &Authority) -> Result<(u64, Option<u64>)> {
        let wait = self.wait_live(ReservationTime::capture(authority)?);
        Ok((self.initial_room().max(u64::from(wait == Some(0))), wait))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    pub probe: Digest,
    pub evidence: Digest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbePhase {
    Prepared,
    Dispatched,
    /// Read-time interpretation after controller restart, never permission to resend.
    Uncertain,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Specification {
    pub route: Digest,
    pub budget_group: Digest,
    pub request_hash: Digest,
    pub connection_digest: Digest,
    pub connection_revision: u64,
    pub recipe_digest: Digest,
}

/// Trusted local operator intent, saved by the caller before reservation. The
/// expected cumulative counter is consumed atomically with the reservation and
/// never reset by budget reconfiguration. Replaying it never creates a permit,
/// even after completion evidence has been replaced by a later completion.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReservationIntent {
    pub nonce: Digest,
    pub expected_used_attempts: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    pub id: Digest,
    pub specification: Specification,
    pub controller_fence: u64,
    pub phase: ProbePhase,
    pub allocated_cost_microusd: u64,
}

/// In-process, non-cloneable dispatch authority. A deserialized Probe is not a permit.
pub struct Reservation {
    policy: Budget,
    probe: Probe,
    owner: Digest,
    admission: Admission,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    Recovery,
    Expansion,
    Refresh,
}
impl Reservation {
    pub fn probe(&self) -> &Probe {
        &self.probe
    }
}
pub struct Dispatch {
    probe: Probe,
}
impl Dispatch {
    pub fn probe(&self) -> &Probe {
        &self.probe
    }
}

/// Only trusted validation of terminal inference, confirmed cancellation or proven
/// non-execution may supply this. An evidence hash alone verifies none of those.
pub struct VerifiedCompletion {
    pub probe: Probe,
    pub evidence: Digest,
}

pub(super) fn create_tables(tx: &redb::WriteTransaction) -> Result<()> {
    db(tx.open_table(BUDGETS))?;
    db(tx.open_table(PROBES))?;
    db(tx.open_table(SCOPES))?;
    Ok(())
}
pub(super) fn upgrade(tx: &redb::WriteTransaction, m: &Meta, names: &[String]) -> Result<()> {
    let tables = [BUDGETS.name(), PROBES.name(), SCOPES.name()];
    if m.schema < 5 {
        require(
            tables.iter().all(|t| !names.iter().any(|n| n == t))
                && m.probe_budgets == 0
                && m.probes == 0
                && m.probe_groups == 0,
        )?;
        create_tables(tx)?;
    } else {
        require(tables.iter().all(|t| names.iter().any(|n| n == t)))?;
    }
    require(
        db(db(tx.open_table(BUDGETS))?.len())? == m.probe_budgets
            && db(db(tx.open_table(PROBES))?.len())? == m.probes
            && db(db(tx.open_table(SCOPES))?.len())? == m.probe_groups
            && m.probe_budgets <= m.groups
            && m.probes <= m.probe_groups
            && m.probe_groups <= m.probes.saturating_mul((MAX_CONSTRAINTS + 1) as u64),
    )
}
pub(super) fn has_budget(tx: &redb::WriteTransaction, group: &Digest) -> Result<bool> {
    Ok(db(db(tx.open_table(BUDGETS))?.get(group.as_str()))?.is_some())
}
fn effective(mut probe: Probe, fence: u64) -> Probe {
    if probe.controller_fence != fence && probe.phase == ProbePhase::Dispatched {
        probe.phase = ProbePhase::Uncertain;
    }
    probe
}
fn valid_spec(s: &Specification, route: &RouteState) -> Result<Vec<Digest>> {
    require(
        s.connection_revision > 0 && route.config.id == s.route && route.config.lane == Lane::Proxy,
    )?;
    let groups = group_ids(route)?;
    require(groups.contains(&s.budget_group))?;
    Ok(groups)
}
fn require_index(
    index: &impl ReadableTable<&'static str, &'static str>,
    groups: &[Digest],
    id: &Digest,
) -> Result<()> {
    for group in groups {
        require(db(index.get(group.as_str()))?.is_some_and(|v| v.value() == id.as_str()))?;
    }
    Ok(())
}

impl Authority {
    /// Recheck existing paid allocations without letting an operator expansion
    /// probe consume their learned-health allowance. The probe still occupies
    /// every physical scope. Only its own recovery scopes receive credit, from
    /// exact durable indexes in the caller's reservation transaction; no new
    /// admission or evidence renewal is granted here.
    pub(super) fn reserved_allowances(
        &self,
        groups: &[Group],
        route: &RouteState,
        scopes: &impl ReadableTable<&'static str, &'static str>,
        probes: &impl ReadableTable<&'static str, &'static [u8]>,
        routes: &impl ReadableTable<&'static str, &'static [u8]>,
    ) -> Result<Allowances> {
        let physically_fits = groups.iter().all(|g| g.occupied <= g.ceiling)
            && route.occupied <= route.config.max_concurrency;
        let mut paid_groups = groups.to_vec();
        let mut paid_route = route.clone();
        for group in &mut paid_groups {
            let Some(id) = db(scopes.get(group.id.as_str()))? else {
                continue;
            };
            let probe: Probe = read(probes, id.value())?;
            require(probe.id.as_str() == id.value())?;
            let probe_route: RouteState = read(routes, probe.specification.route.as_str())?;
            let ids = valid_spec(&probe.specification, &probe_route)?;
            require(ids.contains(&group.id))?;
            require_index(scopes, &ids, &probe.id)?;
            if probe.controller_fence != self.fence
                || !matches!(probe.phase, ProbePhase::Prepared | ProbePhase::Dispatched)
            {
                continue;
            }
            if group.mode == GroupMode::Observed && group.id == probe.specification.budget_group {
                group.occupied = group.occupied.checked_sub(1).ok_or(Error::Invalid)?;
            }
            if probe.specification.route == route.config.id {
                // The same probe is indexed in every shared group. Discount it
                // only once for its route, never for a different model/alias.
                paid_route.occupied = route.occupied.checked_sub(1).ok_or(Error::Invalid)?;
            }
        }
        let mut allowances = self.allowances(&paid_groups, &paid_route, self.now()?)?;
        allowances.fits &= physically_fits;
        Ok(allowances)
    }

    /// Pure identity derivation, including every authority/specification field.
    /// The caller can durably retain the original ID before any reservation.
    /// This hash is not a Reservation or Dispatch capability.
    pub fn probe_intent_id(
        &self,
        specification: &Specification,
        intent: &ReservationIntent,
    ) -> Result<Digest> {
        if intent.expected_used_attempts == u64::MAX {
            return Err(Error::ProbeBudget);
        }
        require(specification.connection_revision > 0)?;
        let bytes = mayhem_proto::stable_json_bytes(&serde_json::json!({
            "schema_version": 1,
            "authority": self.identity,
            "specification": specification,
            "intent": intent,
        }))
        .map_err(|_| Error::Invalid)?;
        Ok(Digest::hash(
            "mayhem/proxy/probe-reservation-intent/v1",
            &[&bytes],
        ))
    }
    /// Trusted operator configuration only. This cannot credit a customer wallet,
    /// claim a paid receipt, reset spent allowance or release an outstanding probe.
    pub fn configure_probe_budget(&self, group: &Digest, policy: Budget) -> Result<()> {
        require(policy.valid_renewal())?;
        let tx = self.write()?;
        let mut m = meta(&tx)?;
        let _: Group = read(&db(tx.open_table(GROUPS))?, group.as_str())?;
        let mut budgets = db(tx.open_table(BUDGETS))?;
        let previous = db(budgets.get(group.as_str()))?
            .map(|v| decode::<BudgetStatus>(v.value()))
            .transpose()?;
        if previous.as_ref().is_some_and(|b| b.policy == policy) {
            return Ok(());
        }
        let mut status = if let Some(value) = previous {
            value
        } else {
            m.probe_budgets = m.probe_budgets.checked_add(1).ok_or(Error::Invalid)?;
            require(m.probe_budgets <= m.groups)?;
            BudgetStatus {
                policy: policy.clone(),
                used_attempts: 0,
                allocated_cost_microusd: 0,
                last_completed: None,
                last_reservation: None,
                recovery_hold: None,
            }
        };
        status.policy = policy;
        db(budgets.insert(group.as_str(), encode(&status)?.as_slice()))?;
        save_meta(&tx, &m)?;
        drop(budgets);
        self.commit(tx)
    }
    /// Initialize only a brand new authority. No operation can reset a
    /// configured budget or assign a completion to an unobserved probe.
    pub(crate) fn seed_recovered_budget(
        &self,
        group: &Digest,
        policy: Budget,
        used_attempts: u64,
        allocated_cost_microusd: u64,
        hold: RecoveryHold,
    ) -> Result<()> {
        require(
            policy.valid_renewal()
                && allocated_cost_microusd
                    .checked_add(hold.cost_microusd)
                    .is_some_and(|n| n <= policy.max_cost_microusd)
                && used_attempts.checked_add(hold.attempts).is_some(),
        )?;
        let tx = self.write()?;
        let mut m = meta(&tx)?;
        let _: Group = read(&db(tx.open_table(GROUPS))?, group.as_str())?;
        require(m.probe_budgets == 0 && m.leases == 0 && m.probes == 0 && m.fence == 1)?;
        let mut budgets = db(tx.open_table(BUDGETS))?;
        require(db(budgets.is_empty())?)?;
        let status = BudgetStatus {
            policy,
            used_attempts,
            allocated_cost_microusd,
            last_completed: None,
            recovery_hold: Some(hold),
            last_reservation: Some(ReservationTime::capture(self)?),
        };
        db(budgets.insert(group.as_str(), encode(&status)?.as_slice()))?;
        m.probe_budgets = 1;
        save_meta(&tx, &m)?;
        drop(budgets);
        self.commit(tx)
    }

    pub fn probe_budget(&self, group: &Digest) -> Result<Option<BudgetStatus>> {
        self.healthy()?;
        let tx = db(self.database.begin_read())?;
        db(db(tx.open_table(BUDGETS))?.get(group.as_str()))?
            .map(|v| decode(v.value()))
            .transpose()
    }
    /// Separate recovery path: ordinary requests still require full live health.
    /// This ignores only health allowance, never physical/configured ceilings or
    /// active/uncertain work. Obtain a due Monitor::observe_recovery first.
    pub fn reserve_probe(&self, specification: Specification) -> Result<Reservation> {
        self.reserve_probe_inner(specification, None, Admission::Recovery)
    }
    /// A single attempt for a previously persisted intent. Duplicate/stale
    /// callers must recover the original ID; no existing reservation is ever
    /// turned back into a consumable dispatch capability.
    pub fn reserve_probe_once(
        &self,
        specification: Specification,
        intent: ReservationIntent,
    ) -> Result<Reservation> {
        let id = self.probe_intent_id(&specification, &intent)?;
        self.reserve_probe_inner(
            specification,
            Some((id, intent.expected_used_attempts)),
            Admission::Recovery,
        )
    }
    pub(crate) fn reserve_capacity_probe(
        &self,
        specification: Specification,
        intent: Option<ReservationIntent>,
    ) -> Result<Reservation> {
        let intent = intent
            .map(|intent| {
                self.probe_intent_id(&specification, &intent)
                    .map(|id| (id, intent.expected_used_attempts))
            })
            .transpose()?;
        self.reserve_probe_inner(specification, intent, Admission::Expansion)
    }
    /// Proactive monitoring consumes only already-healthy free capacity. Unlike
    /// recovery/expansion, it may not bypass any live health allowance.
    pub(crate) fn reserve_refresh_probe(
        &self,
        specification: Specification,
        intent: Option<ReservationIntent>,
    ) -> Result<Reservation> {
        let intent = intent
            .map(|intent| {
                self.probe_intent_id(&specification, &intent)
                    .map(|id| (id, intent.expected_used_attempts))
            })
            .transpose()?;
        self.reserve_probe_inner(specification, intent, Admission::Refresh)
    }
    fn reserve_probe_inner(
        &self,
        specification: Specification,
        intent: Option<(Digest, u64)>,
        admission: Admission,
    ) -> Result<Reservation> {
        let tx = self.write()?;
        let mut m = meta(&tx)?;
        // Check the monotonic counter before any occupancy/health decision. A
        // closed intent remains stale without retaining a per-attempt tombstone.
        if let Some((_, expected)) = &intent {
            let budgets = db(tx.open_table(BUDGETS))?;
            let budget = db(budgets.get(specification.budget_group.as_str()))?
                .map(|v| decode::<BudgetStatus>(v.value()))
                .transpose()?
                .ok_or(Error::ProbeBudget)?;
            if budget.used_attempts != *expected {
                return Err(Error::Stale);
            }
        }
        if m.leases.saturating_add(m.probes) >= self.limits.max_leases {
            return Err(Error::Quota);
        }
        let mut routes = db(tx.open_table(ROUTES))?;
        let mut route: RouteState = read(&routes, specification.route.as_str())?;
        let ids = valid_spec(&specification, &route)?;
        let mut scopes = db(tx.open_table(SCOPES))?;
        for group in &ids {
            if db(scopes.get(group.as_str()))?.is_some() {
                return Err(Error::InUse);
            }
        }
        let mut groups = db(tx.open_table(GROUPS))?;
        let mut values = load_groups(&groups, &route)?;
        if admission == Admission::Expansion
            && self.allowances(&values, &route, self.now()?)?.free != 0
        {
            return Err(Error::Busy);
        }
        let allowances = if admission == Admission::Refresh {
            self.allowances(&values, &route, self.now()?)?
        } else {
            self.allowances_with_recovery(
                &values,
                &route,
                self.now()?,
                Some(&specification.budget_group),
                (admission == Admission::Expansion).then_some(false),
            )?
        };
        if allowances.free == 0 {
            return Err(Error::Busy);
        }
        let mut budgets = db(tx.open_table(BUDGETS))?;
        let mut budget = db(budgets.get(specification.budget_group.as_str()))?
            .map(|v| decode::<BudgetStatus>(v.value()))
            .transpose()?
            .ok_or(Error::ProbeBudget)?;
        let attempts = budget
            .used_attempts
            .checked_add(1)
            .ok_or(Error::ProbeBudget)?;
        let cost = budget
            .allocated_cost_microusd
            .checked_add(budget.policy.per_attempt_cost_microusd)
            .ok_or(Error::ProbeBudget)?;
        // The spend, rate timestamp, fence and physical capacity commit in
        // the same transaction. Neither retries nor restarts mint permits.
        let now = ReservationTime::capture(self)?;
        if !budget.permits(now) || cost > budget.policy.max_cost_microusd {
            return Err(Error::ProbeBudget);
        }
        let id = match intent {
            Some((id, _)) => id,
            None => {
                let mut entropy = [0u8; 32];
                getrandom::fill(&mut entropy).map_err(|_| Error::Storage)?;
                Digest::hash("mayhem/proxy/recovery-probe/v1", &[&entropy])
            }
        };
        let mut probes = db(tx.open_table(PROBES))?;
        if db(probes.get(id.as_str()))?.is_some() {
            return Err(Error::Invalid);
        }
        let probe = Probe {
            id,
            specification,
            controller_fence: self.fence,
            phase: ProbePhase::Prepared,
            allocated_cost_microusd: budget.policy.per_attempt_cost_microusd,
        };
        for group in &mut values {
            group.occupied = group.occupied.checked_add(1).ok_or(Error::Invalid)?;
            db(groups.insert(group.id.as_str(), encode(group)?.as_slice()))?;
            db(scopes.insert(group.id.as_str(), probe.id.as_str()))?;
        }
        route.occupied = route.occupied.checked_add(1).ok_or(Error::Invalid)?;
        budget.last_reservation = Some(now);
        budget.used_attempts = attempts;
        budget.allocated_cost_microusd = cost;
        m.probes = m.probes.checked_add(1).ok_or(Error::Invalid)?;
        m.probe_groups = m
            .probe_groups
            .checked_add(ids.len() as u64)
            .ok_or(Error::Invalid)?;
        db(routes.insert(route.config.id.as_str(), encode(&route)?.as_slice()))?;
        db(budgets.insert(
            probe.specification.budget_group.as_str(),
            encode(&budget)?.as_slice(),
        ))?;
        db(probes.insert(probe.id.as_str(), encode(&probe)?.as_slice()))?;
        save_meta(&tx, &m)?;
        drop((routes, groups, budgets, scopes, probes));
        self.commit(tx)?;
        Ok(Reservation {
            policy: budget.policy,
            probe,
            owner: self.nonce.clone(),
            admission,
        })
    }
    /// Commit before sending. No read/reconnect can recreate this consumable permit.
    pub fn dispatch_probe(&self, reservation: Reservation) -> Result<Dispatch> {
        if reservation.owner != self.nonce || reservation.probe.controller_fence != self.fence {
            return Err(Error::Stale);
        }
        let tx = self.write()?;
        let mut probes = db(tx.open_table(PROBES))?;
        let mut probe: Probe = read(&probes, reservation.probe.id.as_str())?;
        require(probe == reservation.probe && probe.phase == ProbePhase::Prepared)?;
        let route: RouteState = read(
            &db(tx.open_table(ROUTES))?,
            probe.specification.route.as_str(),
        )?;
        let ids = valid_spec(&probe.specification, &route)?;
        require_index(&db(tx.open_table(SCOPES))?, &ids, &probe.id)?;
        let groups = load_groups(&db(tx.open_table(GROUPS))?, &route)?;
        let allowances = if reservation.admission == Admission::Refresh {
            self.allowances(&groups, &route, self.now()?)?
        } else {
            self.allowances_with_recovery(
                &groups,
                &route,
                self.now()?,
                Some(&probe.specification.budget_group),
                (reservation.admission == Admission::Expansion).then_some(true),
            )?
        };
        if !allowances.fits {
            return Err(Error::Busy);
        }
        // A lowered/disabled allowance stops an unsent probe; allocations already
        // dispatched remain accounted regardless of later policy changes.
        let budget: BudgetStatus = read(
            &db(tx.open_table(BUDGETS))?,
            probe.specification.budget_group.as_str(),
        )?;
        if budget.policy != reservation.policy
            || budget.allocated_cost_microusd > budget.policy.max_cost_microusd
        {
            return Err(Error::ProbeBudget);
        }
        probe.phase = ProbePhase::Dispatched;
        db(probes.insert(probe.id.as_str(), encode(&probe)?.as_slice()))?;
        drop(probes);
        self.commit(tx)?;
        Ok(Dispatch { probe })
    }
    /// One bounded lookup for any shared scope; unknown probes never expire.
    pub fn probe_for_group(&self, group: &Digest) -> Result<Option<Probe>> {
        self.healthy()?;
        let tx = db(self.database.begin_read())?;
        let scopes = db(tx.open_table(SCOPES))?;
        let Some(id) = db(scopes.get(group.as_str()))? else {
            return Ok(None);
        };
        let probe: Probe = read(&db(tx.open_table(PROBES))?, id.value())?;
        require(probe.id.as_str() == id.value())?;
        let route: RouteState = read(
            &db(tx.open_table(ROUTES))?,
            probe.specification.route.as_str(),
        )?;
        let ids = valid_spec(&probe.specification, &route)?;
        require(ids.contains(group))?;
        require_index(&scopes, &ids, &probe.id)?;
        Ok(Some(effective(probe, self.fence)))
    }
    /// Prepared is durable proof that no dispatch permit was issued. Safe after
    /// restart too; the consumed operator allowance is conservatively not refunded.
    pub fn cancel_prepared_probe(&self, id: &Digest) -> Result<bool> {
        let tx = self.write()?;
        let probes = db(tx.open_table(PROBES))?;
        let Some(value) = db(probes.get(id.as_str()))? else {
            return Ok(false);
        };
        let probe: Probe = decode(value.value())?;
        require(probe.id == *id && probe.phase == ProbePhase::Prepared)?;
        drop(value);
        drop(probes);
        release(
            &tx,
            &probe,
            Digest::hash(
                "mayhem/proxy/unsent-probe/v1",
                &[probe.id.as_str().as_bytes()],
            ),
        )?;
        self.commit(tx)?;
        Ok(true)
    }
    pub fn complete_probe(&self, proof: VerifiedCompletion) -> Result<bool> {
        let tx = self.write()?;
        let probes = db(tx.open_table(PROBES))?;
        let Some(value) = db(probes.get(proof.probe.id.as_str()))? else {
            return Ok(false);
        };
        let probe: Probe = decode(value.value())?;
        require(
            probe.phase == ProbePhase::Dispatched
                && effective(probe.clone(), self.fence) == proof.probe,
        )?;
        drop(value);
        drop(probes);
        release(&tx, &probe, proof.evidence)?;
        self.commit(tx)?;
        Ok(true)
    }
}

fn release(tx: &redb::WriteTransaction, probe: &Probe, evidence: Digest) -> Result<()> {
    let mut m = meta(tx)?;
    let mut groups = db(tx.open_table(GROUPS))?;
    let mut routes = db(tx.open_table(ROUTES))?;
    let mut route: RouteState = read(&routes, probe.specification.route.as_str())?;
    let ids = valid_spec(&probe.specification, &route)?;
    let mut scopes = db(tx.open_table(SCOPES))?;
    require_index(&scopes, &ids, &probe.id)?;
    for mut group in load_groups(&groups, &route)? {
        group.occupied = group.occupied.checked_sub(1).ok_or(Error::Invalid)?;
        db(groups.insert(group.id.as_str(), encode(&group)?.as_slice()))?;
        db(scopes.remove(group.id.as_str()))?;
    }
    route.occupied = route.occupied.checked_sub(1).ok_or(Error::Invalid)?;
    let mut budgets = db(tx.open_table(BUDGETS))?;
    let mut budget: BudgetStatus = read(&budgets, probe.specification.budget_group.as_str())?;
    budget.last_completed = Some(Completion {
        probe: probe.id.clone(),
        evidence,
    });
    db(budgets.insert(
        probe.specification.budget_group.as_str(),
        encode(&budget)?.as_slice(),
    ))?;
    db(routes.insert(route.config.id.as_str(), encode(&route)?.as_slice()))?;
    db(db(tx.open_table(PROBES))?.remove(probe.id.as_str()))?;
    m.probes = m.probes.checked_sub(1).ok_or(Error::Invalid)?;
    m.probe_groups = m
        .probe_groups
        .checked_sub(ids.len() as u64)
        .ok_or(Error::Invalid)?;
    save_meta(tx, &m)
}

#[cfg(test)]
mod renewal_tests {
    use super::*;
    fn time(tick_ms: u64, utc_ms: u64, fence: u64) -> ReservationTime {
        ReservationTime {
            tick_ms,
            utc_ms,
            fence,
        }
    }
    fn spent() -> BudgetStatus {
        BudgetStatus {
            policy: Budget {
                max_attempts: 1,
                max_cost_microusd: 0,
                per_attempt_cost_microusd: 0,
                renew_every_seconds: Some(30),
            },
            used_attempts: 1,
            allocated_cost_microusd: 0,
            last_completed: None,
            last_reservation: Some(time(1000, 10000, 1)),
            recovery_hold: None,
        }
    }
    #[test]
    fn controller_recovery_preserves_holds_and_never_issues_a_backlog() {
        let mut b = spent();
        b.policy.max_attempts = 25_000;
        b.used_attempts = 731;
        b.recovery_hold = Some(RecoveryHold {
            attempts: 24_269,
            cost_microusd: 0,
        });
        let mut b: BudgetStatus = decode(&encode(&b).unwrap()).unwrap();
        assert_eq!(b.remaining_at(39_999), 0);
        assert_eq!(b.remaining_at(40_000), 1);
        assert_eq!(b.remaining_at(u64::MAX), 1);
        b.policy.renew_every_seconds = None;
        assert_eq!(b.remaining_at(u64::MAX), 0);
        b.policy.max_attempts += 2;
        assert_eq!(b.remaining_at(1), 2);
        b.policy.per_attempt_cost_microusd = 10;
        b.policy.max_cost_microusd = 250_000;
        b.allocated_cost_microusd = 7310;
        b.recovery_hold.as_mut().unwrap().cost_microusd = 242_690;
        b.policy.renew_every_seconds = Some(30);
        assert_eq!(b.remaining_at(u64::MAX), 0);
        b.policy.max_cost_microusd += 10;
        assert_eq!(b.remaining_at(1), 1);
        b.used_attempts += 1;
        b.allocated_cost_microusd += 10;
        assert_eq!(b.remaining_at(u64::MAX), 0);
    }
    #[test]
    fn old_grants_preserve_bytes_and_exhaustion_until_consent() {
        let bytes=br#"{"policy":{"max_attempts":1,"max_cost_microusd":0,"per_attempt_cost_microusd":0},"used_attempts":1,"allocated_cost_microusd":0,"last_completed":null}"#;
        let mut b: BudgetStatus = decode(bytes).unwrap();
        assert_eq!(encode(&b).unwrap(), bytes);
        assert_eq!(b.remaining_at(u64::MAX), 0);
        assert_eq!(b.retry_after_ms(u64::MAX), None);
        b.policy.renew_every_seconds = Some(30);
        assert_eq!(b.remaining_at(1_000), 1);
    }
    #[test]
    fn renewals_use_monotonic_time_then_persist_last_charge_across_fences() {
        let mut b = spent();
        assert!(!b.permits(time(30999, u64::MAX, 1)));
        assert!(b.permits(time(31000, 1, 1)));
        assert!(!b.permits(time(0, 39999, 2)));
        assert!(!b.permits(time(0, 5, 2)));
        assert!(b.permits(time(0, 40000, 2)));
        assert_eq!(b.remaining_at(u64::MAX), 1);
        assert_eq!(b.retry_after_ms(39999), Some(1));
        for n in 2..=10_000 {
            let at = time(n * 1_000_000, n * 1_000_000, 2);
            assert!(b.permits(at));
            b.used_attempts += 1;
            b.last_reservation = Some(at);
            assert!(!b.permits(at));
            assert_eq!(b.remaining_at(at.utc_ms), 0);
        }
        b.policy.renew_every_seconds = None;
        assert_eq!(b.remaining_at(u64::MAX), 0);
    }
    #[test]
    fn absolute_spend_and_counter_limits_dominate_elapsed_time() {
        let mut b = spent();
        b.policy.per_attempt_cost_microusd = 11;
        b.policy.max_cost_microusd = 32;
        b.allocated_cost_microusd = 11;
        assert_eq!(b.remaining_at(40_000), 1);
        b.allocated_cost_microusd = 22;
        assert_eq!(b.remaining_at(u64::MAX), 0);
        assert_eq!(b.retry_after_ms(u64::MAX), None);
        b.policy.max_cost_microusd = 33;
        b.used_attempts = u64::MAX;
        assert!(!b.permits(time(u64::MAX, u64::MAX, 1)));
        for invalid in [0, 14, 86401, u64::MAX] {
            b.policy.renew_every_seconds = Some(invalid);
            assert!(!b.policy.valid_renewal());
        }
    }
}
