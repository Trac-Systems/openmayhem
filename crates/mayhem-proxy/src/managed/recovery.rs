use super::*;
use std::collections::BTreeSet;
use tokio::task::JoinSet;

pub(super) struct Entry {
    pub route: Digest,
    pub monitor: Monitor,
    pub owner: Arc<probes::Controller>,
    pub renewable: bool,
}
#[derive(Clone, Default, Serialize)]
pub struct Health {
    pub running: bool,
    pub active: usize,
    pub completed: u64,
    pub failed: u64,
    /// At most one closed-vocabulary diagnosis per configured route. No history,
    /// prompts, credentials, upstream URLs or arbitrary error strings.
    pub failures: BTreeMap<Digest, Failure>,
}

#[derive(Clone, Serialize)]
pub struct Failure {
    pub code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream: Option<crate::connector::failure::Failure>,
}

enum ProbeRun {
    NotDue,
    Budget(Option<u64>),
    Finished(Option<Failure>),
}

impl Health {
    fn record(&mut self, route: &Digest, result: ProbeRun) {
        let ProbeRun::Finished(failure) = result else {
            return;
        };
        self.completed = self.completed.saturating_add(1);
        if let Some(failure) = failure {
            self.failed = self.failed.saturating_add(1);
            self.failures.insert(route.clone(), failure);
        } else {
            self.failures.remove(route);
        }
    }
}

fn failure(error: probes::ProbeError) -> Failure {
    use crate::execution::Error as E;
    use probes::ProbeError as P;
    let code = match error {
        P::Configuration => "probe_configuration",
        P::Health(health::Error::RecoveryBusy) => "recovery_not_due",
        P::Health(_) => "health_unavailable",
        P::Execution(E::Capacity(capacity::Error::ProbeBudget)) => "probe_budget_exhausted",
        P::Execution(E::Capacity(capacity::Error::InUse | capacity::Error::ExistingWork)) => {
            "retained_work"
        }
        P::Execution(E::Capacity(_)) => "capacity_unavailable",
        P::Execution(E::Upstream(value) | E::Decoder(crate::worker::Error::Upstream(value))) => {
            return Failure {
                code: "upstream_failure",
                upstream: Some(value),
            };
        }
        P::Execution(E::Decoder(crate::worker::Error::Start)) => "decoder_start",
        P::Execution(E::Decoder(crate::worker::Error::Identity)) => "decoder_identity",
        P::Execution(E::Decoder(crate::worker::Error::ProcessingTimeout)) => {
            "decoder_processing_timeout"
        }
        P::Execution(E::Decoder(_)) => "decoder_failure",
        P::Execution(E::Endpoint(_)) => "endpoint_validation",
        P::Execution(E::RecoveryRequired | E::ExistingResult) => "retained_work",
        P::Execution(E::Cancelled) => "cancelled",
        P::Execution(E::Journal(_) | E::StorageCapacity | E::StorageWorker) => {
            "storage_unavailable"
        }
        P::Execution(E::Configuration | E::Binding) => "probe_configuration",
        P::Execution(E::Financial(_)) => "financial_unavailable",
        P::Execution(E::TransportWorker) => "transport_worker",
    };
    Failure {
        code,
        upstream: None,
    }
}
pub(super) struct Runner {
    entries: Vec<Entry>,
    concurrency: usize,
    interval: Duration,
}
impl Runner {
    pub fn new(entries: Vec<Entry>, concurrency: usize, interval: Duration) -> Self {
        Self {
            entries,
            concurrency,
            interval,
        }
    }
    pub async fn run(
        self,
        mut stop: watch::Receiver<bool>,
        updates: watch::Sender<Health>,
    ) -> Result<()> {
        let mut pending: JoinSet<(usize, ProbeRun)> = JoinSet::new();
        let (shutdown, stopping) = watch::channel(false);
        let mut active = BTreeSet::new();
        let mut cursor = 0;
        // The default 30 s recovery polling interval can skip the entire
        // pre-expiry window. Extra ticks are memory-only and can schedule
        // only due refreshes for operators who consented to renewal.
        let mut next = vec![tokio::time::Instant::now(); self.entries.len()];
        let mut deferred = vec![None; self.entries.len()];
        let mut exhausted = BTreeSet::new();
        let period = if self.entries.iter().any(|e| e.renewable) {
            self.interval.min(Duration::from_secs(2))
        } else {
            self.interval
        };
        let mut timer = tokio::time::interval(period);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut health = Health {
            running: true,
            ..Health::default()
        };
        updates.send_replace(health.clone());
        let result = loop {
            tokio::select! {
                biased;
                _ = stopped(&mut stop) => break Ok(()),
                value = pending.join_next(), if !pending.is_empty() => {
                    match value {
                        Some(Ok((id, result))) => {
                            active.remove(&id);
                            let result=if let ProbeRun::Budget(wait)=result {
                                if let Some(ms)=wait {
                                    deferred[id]=Some(tokio::time::Instant::now()+Duration::from_millis(ms.clamp(1_000,86_400_000)));
                                    ProbeRun::NotDue
                                }else{
                                    // This controller's non-renewable attempt or cost ceiling
                                    // cannot change without an explicitly reviewed replacement.
                                    exhausted.insert(id);
                                    ProbeRun::Finished(Some(Failure{code:"probe_budget_exhausted",upstream:None}))
                                }
                            }else{result};
                            health.record(&self.entries[id].route, result);
                        },
                        _ => break Err(Error::Task),
                    }
                },
                _ = timer.tick() => {
                    // One bounded visit to the configured routes; never receipt
                    // history. Rotate after the last examined route for fairness.
                    for _ in 0..self.entries.len() {
                        if pending.len() >= self.concurrency { break; }
                        let i = cursor;
                        cursor = (cursor + 1) % self.entries.len();
                        let entry = &self.entries[i];
                        if active.contains(&i) || exhausted.contains(&i) { continue; }
                        let now=tokio::time::Instant::now();
                        if deferred[i].is_some_and(|due|now<due) { continue; }
                        let resumed=deferred[i].take().is_some();
                        if !resumed && now<next[i] && !(entry.renewable && entry.owner.refresh_due()) { continue; }
                        next[i]=now+self.interval;
                        let Ok(view) = entry.monitor.snapshot(&entry.route) else { continue };
                        if view.recovery_after_ms > 0 || view.recovery_in_progress { continue; }
                        active.insert(i);
                        let owner = entry.owner.clone();
                        let mut stopping = stopping.clone();
                        pending.spawn(async move {
                            let result = match owner.run_until(stopped(&mut stopping)).await {
                                Err(probes::ProbeError::Health(health::Error::RecoveryBusy)) => ProbeRun::NotDue,
                                Err(probes::ProbeError::Execution(crate::execution::Error::Capacity(capacity::Error::ProbeBudget))) => match owner.budget_wait().await {
                                    Ok(wait)=>ProbeRun::Budget(wait),
                                    Err(error)=>ProbeRun::Finished(Some(failure(error.into()))),
                                },
                                value => ProbeRun::Finished(value.err().map(failure)),
                            };
                            (i, result)
                        });
                    }
                }
            }
            health.active = pending.len();
            updates.send_replace(health.clone());
        };
        // Shutdown ends unresolved network waits while retaining their dispatch.
        // Join instead of aborting: verified completion may be committing locally.
        shutdown.send_replace(true);
        while let Some(value) = pending.join_next().await {
            match value {
                Ok((id, result)) => health.record(&self.entries[id].route, result),
                Err(_) => {
                    health.failed = health.failed.saturating_add(1);
                }
            }
        }
        health.running = false;
        health.active = 0;
        updates.send_replace(health);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_diagnosis_keeps_budget_and_transport_failures_distinct_without_raw_errors() {
        use crate::{
            connector::failure::{Code, Execution, Scope, Stage},
            execution::Error,
        };
        let budget = failure(probes::ProbeError::Execution(Error::Capacity(
            capacity::Error::ProbeBudget,
        )));
        assert_eq!(budget.code, "probe_budget_exhausted");
        let raw = failure(probes::ProbeError::Execution(Error::Financial(
            crate::invalid("secret prompt https://private.example/key"),
        )));
        let encoded = serde_json::to_string(&raw).unwrap();
        assert_eq!(encoded, r#"{"code":"financial_unavailable"}"#);
        let upstream = failure(probes::ProbeError::Execution(Error::Upstream(
            crate::connector::failure::Failure::new(
                Code::UpstreamTimeout,
                Scope::Model,
                Stage::ResponseBody,
                Execution::Unknown,
            ),
        )));
        let value = serde_json::to_value(&upstream).unwrap();
        assert_eq!(value["upstream"]["execution"], "unknown");
        assert_eq!(value["upstream"]["code"], "upstream_timeout");
        assert_eq!(
            failure(probes::ProbeError::Execution(Error::Decoder(
                crate::worker::Error::Start
            )))
            .code,
            "decoder_start"
        );
    }
}
