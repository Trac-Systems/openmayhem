//! Private, advisory provider diagnostics. The service remains the only owner of
//! capacity.redb. Readers can never reserve, reconfigure or publish from this file.
use super::*;
use crate::{capacity, managed, presence};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const MAX_AGE_MS: u64 = 15_000;
const FILE: &str = "monitoring.json";
const MAX_BYTES_ON_DISK: usize = 4 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Sent {
    route: Digest,
    state: presence::State,
    reason: presence::Reason,
    expires_ms: u64,
    evidence_expires_ms: u64,
    free_slots: u32,
}
impl Sent {
    pub(crate) fn new(route: &Digest, b: &presence::Body) -> Self {
        Self {
            route: route.clone(),
            state: b.state,
            reason: b.reason,
            expires_ms: b.expires_ms,
            evidence_expires_ms: b
                .evidence_expires_ms
                .min(b.speed.as_ref().map_or(u64::MAX, |s| s.expires_ms)),
            free_slots: b.free_slots,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Allowance {
    pub used_attempts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_hold: Option<capacity::probes::RecoveryHold>,
    pub max_attempts: u64,
    pub remaining_by_budget: u64,
    pub renew_every_seconds: Option<u64>,
    pub retry_after_ms: Option<u64>,
    pub allocated_cost_microusd: u64,
    pub max_cost_microusd: u64,
    pub per_attempt_cost_microusd: u64,
    pub outstanding_probe: bool,
}
impl Allowance {
    fn observe(cap: &capacity::Authority, group: &Digest) -> Option<Self> {
        let b = cap.probe_budget(group).ok()??;
        let (remaining_by_budget, retry_after_ms) = b.live_remaining(cap).ok()?;
        Some(Self {
            used_attempts: b.used_attempts,
            recovery_hold: b.recovery_hold.clone(),
            max_attempts: b.policy.max_attempts,
            remaining_by_budget,
            renew_every_seconds: b.policy.renew_every_seconds,
            retry_after_ms,
            allocated_cost_microusd: b.allocated_cost_microusd,
            max_cost_microusd: b.policy.max_cost_microusd,
            per_attempt_cost_microusd: b.policy.per_attempt_cost_microusd,
            outstanding_probe: cap.probe_for_group(group).ok()?.is_some(),
        })
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    running: bool,
    connected: bool,
    heartbeat_until: Option<u64>,
    ready_until: Option<u64>,
    sent_slots: u32,
    free_slots: Option<u32>,
    reason: presence::Reason,
    needs_speed: bool,
    speed_until: Option<u64>,
    recovery_enabled: bool,
    recovering: bool,
    recovery_failure: Option<String>,
    allowance: Option<Allowance>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    config: Digest,
    observed_ms: u64,
    routes: BTreeMap<Digest, Sample>,
}
/// Only a lower bound. Never restore readiness, a grant, or a claim that
/// the upstream stopped from an old monitoring sample.
pub(super) fn recovery_sample(
    directory: &Path,
    config: &Digest,
    route: &Digest,
) -> Result<Option<(u64, Allowance)>> {
    let path = directory.join(FILE);
    if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let raw = private_file(&path, MAX_BYTES_ON_DISK).map_err(|_| Error::Protection)?;
    let mut snap: Snapshot = serde_json::from_slice(&raw).map_err(|_| Error::Invalid)?;
    if snap.config != *config || snap.routes.len() != 1 {
        return Err(Error::Recovery(
            "monitoring snapshot belongs to a different Run",
        ));
    }
    let sample = snap.routes.remove(route).ok_or(Error::Invalid)?;
    Ok(sample.allowance.map(|a| (snap.observed_ms, a)))
}

struct Binding {
    group: Digest,
    needs_speed: bool,
    recovery: bool,
}
/// A single background task writes one bounded, coalesced snapshot per store.
/// No HTTP handler or token path does I/O to collect monitoring observations.
#[derive(Clone)]
pub struct Publisher {
    config: Digest,
    directory: PathBuf,
    capacity: Arc<capacity::Authority>,
    routes: Arc<BTreeMap<Digest, Binding>>,
}
impl Publisher {
    pub(crate) fn new(
        config: Digest,
        directory: &Path,
        capacity: &Arc<capacity::Authority>,
        routes: &[managed::Route],
    ) -> Self {
        Self {
            config,
            directory: directory.to_owned(),
            capacity: capacity.clone(),
            routes: Arc::new(
                routes
                    .iter()
                    .map(|r| {
                        (
                            r.spec.id.clone(),
                            Binding {
                                group: r.spec.connection.clone(),
                                needs_speed: r.spec.tokenizer.is_some(),
                                recovery: r.spec.recovery.is_some(),
                            },
                        )
                    })
                    .collect(),
            ),
        }
    }

    fn write(&self, h: &managed::Health, observed_ms: u64) -> Result<()> {
        let mut routes = BTreeMap::new();
        let mut budgets = BTreeMap::new();
        for (route, binding) in self.routes.iter() {
            let allowance = budgets
                .entry(&binding.group)
                .or_insert_with(|| Allowance::observe(&self.capacity, &binding.group))
                .clone();
            let view = h.routes.get(route);
            let speed_until = view.and_then(|v| v.native_speed.as_ref()).map(|s| {
                observed_ms
                    .saturating_sub(s.age_ms)
                    .saturating_add(s.valid_for_ms)
            });
            let free_slots = self.capacity.status(route).ok().map(|c| c.available);
            routes.insert(
                route.clone(),
                Sample {
                    running: h.serving.running,
                    connected: h.presence.connected,
                    heartbeat_until: None,
                    ready_until: None,
                    sent_slots: 0,
                    free_slots,
                    reason: view.map_or(presence::Reason::NoEvidence, |v| v.reason.into()),
                    needs_speed: binding.needs_speed,
                    speed_until,
                    recovery_enabled: binding.recovery,
                    recovering: view.is_some_and(|v| v.recovery_in_progress),
                    recovery_failure: h.recovery.failures.get(route).map(|f| f.code.to_owned()),
                    allowance,
                },
            );
        }
        // A route may have several submarkets. Count the route's slots once.
        // Publication is evidence of a local send, never of buyer receipt.
        for sent in h.presence.latest.values() {
            if let Some(row) = routes.get_mut(&sent.route) {
                row.heartbeat_until =
                    Some(row.heartbeat_until.unwrap_or_default().max(sent.expires_ms));
                if sent.state == presence::State::Ready && sent.free_slots > 0 {
                    let until = sent.expires_ms.min(sent.evidence_expires_ms);
                    // Pick one current ready publication, never sum shared slots.
                    if until > observed_ms && until > row.ready_until.unwrap_or_default() {
                        row.ready_until = Some(until);
                        row.sent_slots = sent.free_slots;
                    }
                } else if row.ready_until.is_none()
                    && sent.expires_ms > observed_ms
                    && row.reason == presence::Reason::Fresh
                {
                    row.reason = sent.reason;
                }
            }
        }
        let snapshot = Snapshot {
            config: self.config.clone(),
            observed_ms,
            routes,
        };
        store::Guard::open(&self.directory)?.write_json(FILE, "monitoring.next", &snapshot)
    }

    pub async fn run(self, mut health: tokio::sync::watch::Receiver<managed::Health>) {
        let mut failed = false;
        let mut last = None;
        loop {
            let stopped = health.changed().await.is_err();
            if !stopped
                && last.is_some_and(|t: std::time::Instant| t.elapsed() < Duration::from_secs(5))
            {
                continue;
            }
            let mut sample = health.borrow_and_update().clone();
            if stopped {
                sample.serving.running = false;
            }
            last = Some(std::time::Instant::now());
            let writer = self.clone();
            let result = tokio::task::spawn_blocking(move || {
                writer.write(&sample, flow::declarations::now()?)
            })
            .await;
            let bad = !matches!(result, Ok(Ok(())));
            if bad && !failed {
                eprintln!("Proxy monitoring snapshot unavailable. Check the private runtime directory and disk space.");
            }
            failed = bad;
            if stopped {
                break;
            }
        }
    }
}

#[derive(Serialize)]
pub struct Report {
    pub status: &'static str,
    pub reason: String,
    pub heartbeat: &'static str,
    pub free_slots: Option<u32>,
    pub advertised_free_slots: Option<u32>,
    pub heartbeat_remaining_ms: Option<u64>,
    pub throughput_remaining_ms: Option<u64>,
    pub local_ready: bool,
    /// A locally successful send is not a buyer acknowledgement.
    pub buyer_routing: &'static str,
    pub age_ms: Option<u64>,
    pub throughput_evidence: &'static str,
    pub probe_budget: Option<Allowance>,
    pub recovery_failure: Option<String>,
    pub recommended_action: &'static str,
    pub command: Option<String>,
}
impl Report {
    pub fn unknown(reason: &str) -> Self {
        Self {
            status: "unknown", reason: reason.into(), heartbeat: "unknown",
            free_slots: None, advertised_free_slots: None, local_ready: false,
            heartbeat_remaining_ms: None, throughput_remaining_ms: None,
            buyer_routing: "unverified", age_ms: None, throughput_evidence: "unknown",
            probe_budget: None, recovery_failure: None,
            recommended_action: "Check the matching controller process and its version. Wait for a current local report before diagnosing capacity.",
            command: None,
        }
    }
    fn advise(mut self, status: &'static str, reason: &str, action: &'static str) -> Self {
        self.status = status;
        self.local_ready = status == "ready";
        self.reason = reason.into();
        self.recommended_action = action;
        self
    }
    fn budget(mut self, reason: &str, action: &'static str, name: Option<&named::Name>) -> Self {
        let flag = if reason == "probe_budget_exhausted"
            && self.probe_budget.as_ref().is_some_and(|b| {
                b.per_attempt_cost_microusd == 0 && b.renew_every_seconds.is_none()
            }) {
            " --renew-every-seconds 30"
        } else {
            ""
        };
        self.command =
            name.map(|n| format!("mayhem provider proxy setup probe-budget --name {n}{flag}"));
        self.advise("checking", reason, action)
    }
}
fn diagnose(sample: Sample, observed: u64, now: u64, name: Option<&named::Name>) -> Report {
    let Some(age) = now.checked_sub(observed) else {
        return Report::unknown("snapshot_clock_skew");
    };
    let mut r = Report::unknown("snapshot_stale");
    r.age_ms = Some(age);
    if age >= MAX_AGE_MS {
        return r;
    }
    r.probe_budget = sample.allowance;
    if !sample.running {
        return r.advise("unavailable","controller_inactive","Check the matching controller process and its saved Run. Do not re-enroll or reset its store.");
    }
    r.heartbeat = if !sample.connected {
        "disconnected"
    } else if sample.heartbeat_until.is_some_and(|t| t > now) {
        "published"
    } else {
        "unknown"
    };
    r.throughput_evidence = if !sample.needs_speed {
        "not_required"
    } else {
        match sample.speed_until {
            None => "missing",
            Some(t) if t <= now => "stale",
            _ => "fresh",
        }
    };
    r.free_slots = sample.free_slots;
    r.throughput_remaining_ms = sample.speed_until.map(|t| t.saturating_sub(now));
    if sample.connected {
        r.heartbeat_remaining_ms = sample.heartbeat_until.map(|t| t.saturating_sub(now));
        if r.heartbeat == "published" {
            r.advertised_free_slots = Some(
                if sample.ready_until.is_some_and(|t| t > now)
                    && matches!(r.throughput_evidence, "fresh" | "not_required")
                {
                    sample.sent_slots
                } else {
                    0
                },
            );
        }
    }
    r.recovery_failure = sample
        .recovery_failure
        .filter(|s| s.len() <= 64 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
    if !sample.connected {
        return r.advise("unavailable","presence_disconnected","Check the local peer and bridge connection. Restore heartbeat delivery before changing allowance.");
    }
    if r.heartbeat != "published" {
        return r.advise("checking","heartbeat_missing","Check canonical publication, settlement and the system UTC clock. Confirm that the buyer receives the signed heartbeat.");
    }
    if sample.free_slots.is_none() {
        return r.advise(
            "unknown",
            "capacity_unavailable",
            "Check the controller capacity store. Preserve pending work.",
        );
    }
    if r.advertised_free_slots.is_some_and(|v| v > 0)
        && sample.free_slots.is_some_and(|v| v > 0)
        && matches!(r.throughput_evidence, "fresh" | "not_required")
        && sample.reason == presence::Reason::Fresh
    {
        return r.advise("ready","ready","Verify the exact offer and rail from a buyer. Local readiness alone does not confirm routing.");
    }
    if sample.recovering {
        return r.advise(
            "checking",
            "probe_running",
            "Wait for the current monitoring probe to finish. Do not dispatch another.",
        );
    }
    if r.probe_budget.as_ref().is_some_and(|a| a.outstanding_probe)
        || r.recovery_failure.as_deref() == Some("retained_work")
    {
        return r.advise("checking","retained_work","Inspect retained work and verify the original request's outcome before recovery. Never wipe the store or retry uncertain work.");
    }
    if sample.reason == presence::Reason::Busy
        || (sample.reason == presence::Reason::Fresh && sample.free_slots == Some(0))
    {
        return r.advise(
            "busy",
            "busy",
            "Check current occupancy and configured concurrency. Wait for a free slot.",
        );
    }
    if !sample.recovery_enabled {
        return r.advise(
            "checking",
            "recovery_disabled",
            "Review this Run's recovery setting with the operator before authorizing monitoring.",
        );
    }
    let Some(ref a) = r.probe_budget else {
        return r.advise("unknown","budget_unknown","Inspect the controller's capacity store and permissions. Do not reset monitoring counters.");
    };
    if a.remaining_by_budget == 0 {
        if a.retry_after_ms.is_some() {
            return r.advise("checking","probe_renewal_pending","The allowance renews automatically. Wait for the next eligible probe and check its result.");
        }
        if a.max_cost_microusd
            .saturating_sub(a.allocated_cost_microusd)
            .saturating_sub(a.recovery_hold.as_ref().map_or(0, |h| h.cost_microusd))
            < a.per_attempt_cost_microusd
        {
            return r.budget("probe_cost_limit","Review the absolute monitoring cost cap with the operator. Renewal cannot bypass that cap.",name);
        }
        return r.budget("probe_budget_exhausted","Review a renewal interval or a higher total with the operator. Restarting cannot refill a cumulative allowance.",name);
    }
    if let Some(code) = r
        .recovery_failure
        .clone()
        .filter(|v| v != "probe_budget_exhausted")
    {
        return r.advise("checking",&code,"Check the last recovery failure, upstream availability and streaming output before increasing limits.");
    }
    let code = serde_json::to_value(sample.reason).ok();
    match sample.reason {
        presence::Reason::Fresh => r.advise("checking","awaiting_publication","Wait for a fresh, ready publication and confirm buyer visibility."),
        presence::Reason::Stale | presence::Reason::StaleThroughput | presence::Reason::UnverifiedThroughput | presence::Reason::NoEvidence =>
            r.advise("checking",code.as_ref().and_then(|v|v.as_str()).unwrap_or("missing_evidence"),"Check health and measured speed. A short or buffered response may not refresh speed evidence."),
        _ => r.advise("unavailable",code.as_ref().and_then(|v|v.as_str()).unwrap_or("unavailable"),"Check the upstream response, credentials, rate limits and speed. Wait for verified recovery."),
    }
}

fn read(path: &Path, expected: Option<&Digest>) -> Result<Snapshot> {
    let bytes = private_file(path, MAX_BYTES_ON_DISK).map_err(|_| Error::Protection)?;
    let config: managed::Config = serde_json::from_slice(&bytes).map_err(|_| Error::Invalid)?;
    let digest = config.digest().map_err(|_| Error::Invalid)?;
    require(expected.is_none_or(|d| *d == digest))?;
    let dir = if config.state_dir.is_absolute() {
        config.state_dir
    } else {
        path.parent().ok_or(Error::Invalid)?.join(config.state_dir)
    };
    let bytes = private_file(&dir.join(FILE), MAX_BYTES_ON_DISK).map_err(|_| Error::Protection)?;
    let snapshot: Snapshot = serde_json::from_slice(&bytes).map_err(|_| Error::Invalid)?;
    require(
        snapshot.config == digest
            && !snapshot.routes.is_empty()
            && snapshot.routes.len() == config.routes.len()
            && config
                .routes
                .iter()
                .all(|route| snapshot.routes.contains_key(&route.id)),
    )?;
    Ok(snapshot)
}
pub fn managed_reports(path: &Path) -> Result<BTreeMap<Digest, Report>> {
    let snapshot = read(path, None)?;
    let now = flow::declarations::now()?;
    Ok(snapshot
        .routes
        .into_iter()
        .map(|(id, sample)| (id, diagnose(sample, snapshot.observed_ms, now, None)))
        .collect())
}

pub fn for_setup(config: &FlowConfig, name: Option<&named::Name>) -> Result<Report> {
    Ok(match Store::open(&config.directory)?.inspect_run()? {
        Some(run)=>report(config,&run,name),
        None=>Report::unknown("run_missing").advise("unknown","run_missing","Review and start the existing named setup in the provider wizard. Do not create another admission."),
    })
}
pub(super) fn for_run(config: &FlowConfig, run: &RunReport) -> Report {
    let name = config
        .directory
        .parent()
        .and_then(Path::file_name)
        .and_then(|v| v.to_str())
        .and_then(|v| v.parse::<named::Name>().ok());
    // Avoid suggesting a different named setup for an arbitrary directory.
    let standard = config
        .directory
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .is_some_and(|s| s == "proxy-setup");
    report(config, run, name.as_ref().filter(|_| standard))
}
fn report(config: &FlowConfig, run: &RunReport, name: Option<&named::Name>) -> Report {
    if !run.for_current_configuration {
        return Report::unknown("run_changed");
    }
    let digest = &run.plan.config_digest;
    let path = config
        .directory
        .join(format!("wizard-managed-{}.json", digest.as_str()));
    if let (Ok(snapshot), Ok(now)) = (read(&path, Some(digest)), flow::declarations::now()) {
        if snapshot.routes.len() == 1 {
            if let Some(sample) = snapshot.routes.into_values().next() {
                return diagnose(sample, snapshot.observed_ms, now, name);
            }
        }
    }
    Report::unknown("snapshot_unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Sample {
        Sample {
            running: true,
            connected: true,
            heartbeat_until: Some(50_000),
            ready_until: Some(9_000),
            sent_slots: 1,
            free_slots: Some(1),
            reason: presence::Reason::Fresh,
            needs_speed: true,
            speed_until: Some(9_000),
            recovery_enabled: true,
            recovering: false,
            recovery_failure: None,
            allowance: Some(Allowance {
                used_attempts: 5,
                max_attempts: 5,
                remaining_by_budget: 0,
                renew_every_seconds: None,
                retry_after_ms: None,
                allocated_cost_microusd: 0,
                max_cost_microusd: 0,
                per_attempt_cost_microusd: 0,
                outstanding_probe: false,
                recovery_hold: None,
            }),
        }
    }
    #[test]
    fn readiness_requires_current_evidence_and_never_promises_a_buyer_route() {
        let ready = diagnose(sample(), 1_000, 8_999, None);
        assert!(ready.local_ready);
        assert_eq!(ready.advertised_free_slots, Some(1));
        assert_eq!(ready.throughput_remaining_ms, Some(1));
        assert_eq!(ready.heartbeat_remaining_ms, Some(41_001));
        assert_eq!(ready.buyer_routing, "unverified");
        let expired = diagnose(sample(), 1_000, 9_000, Some(&"my-model".parse().unwrap()));
        assert!(!expired.local_ready);
        assert_eq!(expired.advertised_free_slots, Some(0));
        assert_eq!(expired.throughput_remaining_ms, Some(0));
        assert_eq!(expired.heartbeat, "published");
        assert_eq!(expired.throughput_evidence, "stale");
        assert_eq!(expired.reason, "probe_budget_exhausted");
        assert_eq!(
            expired.command.unwrap(),
            "mayhem provider proxy setup probe-budget --name my-model --renew-every-seconds 30"
        );
        for (now, code) in [(16_000, "snapshot_stale"), (999, "snapshot_clock_skew")] {
            let r = diagnose(sample(), 1_000, now, None);
            assert_eq!(r.reason, code);
            assert!(!r.local_ready && r.probe_budget.is_none());
        }
    }
    #[test]
    fn diagnoses_prioritize_occupancy_and_incomplete_work_over_limit_changes() {
        let check = |s| diagnose(s, 1_000, 9_500, None).reason;
        assert_eq!(
            check(Sample {
                running: false,
                ..sample()
            }),
            "controller_inactive"
        );
        assert_eq!(
            check(Sample {
                connected: false,
                ..sample()
            }),
            "presence_disconnected"
        );
        assert_eq!(
            check(Sample {
                free_slots: Some(0),
                ..sample()
            }),
            "busy"
        );
        assert_eq!(
            check(Sample {
                recovering: true,
                ..sample()
            }),
            "probe_running"
        );
        assert_eq!(
            check(Sample {
                heartbeat_until: None,
                ..sample()
            }),
            "heartbeat_missing"
        );
        let mut s = sample();
        s.allowance.as_mut().unwrap().outstanding_probe = true;
        assert_eq!(check(s), "retained_work");
        let mut s = sample();
        s.allowance.as_mut().unwrap().retry_after_ms = Some(4000);
        assert_eq!(check(s), "probe_renewal_pending");
        let mut s = sample();
        s.allowance.as_mut().unwrap().per_attempt_cost_microusd = 1;
        assert_eq!(check(s), "probe_cost_limit");
    }
}
