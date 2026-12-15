use super::*;
use mayhem_proxy::{
    capacity::{self, probes::Budget},
    execution::probes,
    health,
    supervisor::RefreshPolicy,
};

pub(super) fn setup(f: &Fixture) -> (Arc<capacity::Authority>, health::Monitor) {
    setup_policy(f, None, None)
}
pub(super) fn setup_measured(
    f: &Fixture,
    tokenizer: Digest,
) -> (Arc<capacity::Authority>, health::Monitor) {
    setup_policy(f, Some(tokenizer), None)
}
fn setup_policy(
    f: &Fixture,
    tokenizer: Option<Digest>,
    identity: Option<Identity>,
) -> (Arc<capacity::Authority>, health::Monitor) {
    setup_with_ttl(f, tokenizer, identity, 60_000)
}
fn setup_with_ttl(
    f: &Fixture,
    tokenizer: Option<Digest>,
    identity: Option<Identity>,
    ttl_ms: u64,
) -> (Arc<capacity::Authority>, health::Monitor) {
    let a = Arc::new(
        capacity::Authority::open(
            f._store.path().join("probe-capacity"),
            identity.unwrap_or_else(|| Identity {
                network_id: "918".into(),
                msb_bootstrap: d(1),
                subnet_bootstrap: d(2),
                controller_pubkey: d(3),
            }),
            capacity::Limits {
                max_groups: 4,
                max_routes: 8,
                max_leases: 8,
                max_evidence_age: Duration::from_secs(60),
            },
        )
        .unwrap(),
    );
    a.configure_group(d(10), 2).unwrap();
    a.configure_allocation_group(d(11), 2).unwrap();
    a.configure_route_with_constraints(
        capacity::Route {
            id: d(20),
            group: d(10),
            lane: capacity::Lane::Proxy,
            max_concurrency: 2,
        },
        vec![d(11)],
    )
    .unwrap();
    a.configure_probe_budget(
        &d(10),
        Budget {
            max_attempts: 3,
            max_cost_microusd: 30,
            per_attempt_cost_microusd: 10,
            renew_every_seconds: None,
        },
    )
    .unwrap();
    let m = health::Monitor::new(
        health::Policy {
            max_routes: 8,
            max_classes_per_route: 8,
            evidence_ttl_ms: ttl_ms,
            successes_to_increase: 2,
            bad_samples_to_reduce: 2,
            latency_baseline_samples: 3,
            latency_multiplier: 4,
            latency_increase_ms: 1000,
            min_native_tok_s: 5,
            recovery: RefreshPolicy {
                interval_ms: 10_000,
                page_pause_ms: 1,
                retry_initial_ms: 10,
                retry_max_ms: 100,
                jitter_percent: 0,
            },
        },
        2,
        1,
    )
    .unwrap();
    if let Some(tokenizer) = tokenizer {
        m.register_measured(d(20), 2, tokenizer).unwrap();
    } else {
        m.register(d(20), 2, f.adapter.endpoint() != ProxyEndpoint::Decisions)
            .unwrap();
    }
    a.bind_live(capacity::Scope::Group(d(10)), m.connection_source())
        .unwrap();
    a.bind_live(
        capacity::Scope::Route(d(20)),
        m.route_source(&d(20)).unwrap(),
    )
    .unwrap();
    (a, m)
}
pub(super) fn controller(
    f: &Fixture,
    a: Arc<capacity::Authority>,
    m: health::Monitor,
    body: &[u8],
    streaming: bool,
    timeout: Duration,
) -> Result<probes::Controller, probes::ProbeError> {
    let pool = Arc::new(
        Pool::new(
            env!("CARGO_BIN_EXE_mayhem-proxy-worker"),
            f._work.path(),
            PoolLimits {
                max_children: 2,
                max_buffer_bytes: 64 * 1024 * 1024,
                startup_timeout: Duration::from_secs(5),
                processing_timeout: Duration::from_secs(3),
            },
        )
        .unwrap(),
    );
    probes::Controller::new(
        f.connection.clone(),
        f.adapter.clone(),
        pool,
        a,
        m,
        d(20),
        d(10),
        body,
        streaming,
        probes::Limits {
            max_request_bytes: 16 * 1024,
            max_response_bytes: (32 * 1024)
                .min(f.adapter.limits().response_bytes)
                .min(f.connection.limits().max_response_bytes),
            max_output_tokens: 128,
            timeout,
            storage_workers: 2,
        },
    )
}
pub(super) fn bounded(mut body: Value, endpoint: ProxyEndpoint) -> Vec<u8> {
    if endpoint != ProxyEndpoint::Decisions {
        body[if endpoint == ProxyEndpoint::Responses {
            "max_output_tokens"
        } else {
            "max_tokens"
        }] = json!(64);
    }
    serde_json::to_vec(&body).unwrap()
}
fn probe_counts(a: &capacity::Authority, expected: u32) {
    for group in [10, 11] {
        assert_eq!(a.group_status(&d(group)).unwrap().occupied, expected);
    }
    assert_eq!(a.status(&d(20)).unwrap().route_occupied, expected);
}

#[tokio::test]
async fn idle_refresh_runs_before_expiry_and_remains_budgeted_for_chat_and_decisions() {
    for (endpoint, input, output) in [
        (
            ProxyEndpoint::Chat,
            serde_json::from_slice(&chat()).unwrap(),
            answer(),
        ),
        (
            ProxyEndpoint::Decisions,
            json!({"model":"public-model","state":"hi","questions":{"q":{"type":"noul","instructions":"hello?"}}}),
            json!({"id":"u","answers":{"q":{"type":"noul","noul":0.7}}}),
        ),
    ] {
        let backend = backend(200, output, Duration::ZERO).await;
        let f = Fixture::new(&backend.base, endpoint);
        let (a, m) = setup_with_ttl(&f, None, None, 1_000);
        let body = bounded(input, endpoint);
        let c = controller(
            &f,
            a.clone(),
            m.clone(),
            &body,
            false,
            Duration::from_secs(5),
        )
        .unwrap();
        c.run().await.unwrap();
        assert!(matches!(
            c.run().await,
            Err(probes::ProbeError::Health(health::Error::RecoveryBusy))
        ));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(550)).await;
        assert!(a.status(&d(20)).unwrap().available > 0);
        c.run().await.unwrap();
        assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
        probe_counts(&a, 0);
        // Pass the original expiry; the second real response renewed health.
        tokio::time::sleep(Duration::from_millis(550)).await;
        assert!(a.status(&d(20)).unwrap().available > 0);
        c.run().await.unwrap();
        assert_eq!(backend.calls.load(Ordering::SeqCst), 3);
        tokio::time::sleep(Duration::from_millis(550)).await;
        assert!(matches!(
            c.run().await,
            Err(probes::ProbeError::Execution(Error::Capacity(
                capacity::Error::ProbeBudget
            )))
        ));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 3);
        assert_eq!(a.probe_budget(&d(10)).unwrap().unwrap().used_attempts, 3);
        probe_counts(&a, 0);
        assert!(f
            .journal
            .recovery_page(None, 64)
            .unwrap()
            .records
            .is_empty());
    }
}

#[tokio::test]
async fn actual_probe_completion_can_only_be_retained_for_its_exact_self_test_identity() {
    use mayhem_proxy::{
        conformance::{self, Class, Lookup, Provenance, Subject},
        signing::Authority,
    };
    let backend = backend(200, answer(), Duration::ZERO).await;
    let f = Fixture::new(&backend.base, ProxyEndpoint::Chat);
    let key = ed25519_dalek::SigningKey::from_bytes(&[121; 32]);
    let public = key
        .verifying_key()
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let identity = Identity {
        network_id: "918".into(),
        msb_bootstrap: d(1),
        subnet_bootstrap: d(2),
        controller_pubkey: Digest::new(public).unwrap(),
    };
    let signer = Arc::new(Authority::from_unlocked_wallet(key, identity.clone()).unwrap());
    let network = mayhem_proxy::discovery::Identity {
        network_id: "918".into(),
        msb_bootstrap: d(1).as_str().into(),
        subnet_bootstrap: d(2).as_str().into(),
        contract_version: mayhem_proto::CONTRACT_VERSION,
    };
    let store = Arc::new(
        conformance::Store::open(
            &f._store.path().join("conformance"),
            network,
            conformance::Config {
                schema_version: 1,
                tester: identity.controller_pubkey.clone(),
                ttl_ms: 60000,
                maximum_records: 8,
                maximum_bytes: 8 * 16384,
                minimum_interval_tokens: 2,
                minimum_interval_us: 1000,
                mappings: vec![],
                tokenizer: None,
            },
        )
        .unwrap(),
    );
    let recorder = Arc::new(conformance::Recorder::new(store.clone(), signer).unwrap());
    let (authority, monitor) = setup_policy(&f, None, Some(identity.clone()));
    let request = bounded(
        serde_json::from_slice(&chat()).unwrap(),
        ProxyEndpoint::Chat,
    );
    let result = controller(
        &f,
        authority.clone(),
        monitor,
        &request,
        false,
        Duration::from_secs(5),
    )
    .unwrap()
    .run()
    .await
    .unwrap();
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/routing-profiles-v1.json")).unwrap();
    let mut offer: mayhem_proto::proxy::ProxyOffer =
        serde_json::from_value(fixture["cases"][0]["publication"]["offer"].clone()).unwrap();
    offer.provider_pubkey = identity.controller_pubkey.as_str().into();
    let subject = Subject::new(
        &offer,
        f.adapter.contract_hash().clone(),
        f.adapter.recipe_hash().clone(),
        f.connection.revision(),
    )
    .unwrap();
    recorder
        .retain_probe(subject.clone(), &result.conformance)
        .await
        .unwrap();
    let Lookup::Present(record) = store
        .lookup(
            &subject,
            &Class::request(&serde_json::from_slice::<Value>(&request).unwrap()).unwrap(),
        )
        .unwrap()
    else {
        panic!("probe completion missing")
    };
    record.verify().unwrap();
    assert_eq!(record.body.provenance, Provenance::ProviderSelfTest);
    assert!(record.body.speed.is_none());
    assert_eq!(record.body.session, result.probe);
    let mut wrong = subject.clone();
    wrong.connection_revision += 1;
    assert!(recorder
        .retain_probe(wrong, &result.conformance)
        .await
        .is_err());
    let mut wrong = subject;
    wrong.provider = d(44);
    assert!(recorder
        .retain_probe(wrong, &result.conformance)
        .await
        .is_err());
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    probe_counts(&authority, 0);
}

pub(super) fn vllm_refusal(prefill: bool) -> Value {
    json!({"error":{"message":if prefill {
        "The engine has reached its prefill token backlog limit. Please try again later or on a different instance."
    } else {
        "The engine is currently busy and cannot accept new requests. Please try again later or on a different instance."
    },"type":"Service Unavailable","param":null,"code":503}})
}

#[tokio::test]
async fn audited_refusal_releases_probe_allocation_then_recovers_on_json_and_sse() {
    for streaming in [false, true] {
        for endpoint in [ProxyEndpoint::Chat, ProxyEndpoint::Completions] {
            let mut body = if endpoint == ProxyEndpoint::Chat {
                serde_json::from_slice(&chat()).unwrap()
            } else {
                json!({"model":"public-model","prompt":"hello"})
            };
            if streaming {
                body["stream"] = json!(true);
            }
            let reply = if endpoint == ProxyEndpoint::Chat {
                answer()
            } else {
                json!({"id":"u","choices":[{"index":0,"text":"hello","finish_reason":"stop"}]})
            };
            let output = if streaming {
                if endpoint == ProxyEndpoint::Chat {
                    sse(
                        &[
                            json!({"id":"u","choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":"stop"}]}),
                        ],
                        true,
                    )
                } else {
                    sse(&[reply], true)
                }
            } else {
                serde_json::to_vec(&reply).unwrap()
            };
            let b = backend_sequence(
                vec![
                    (
                        503,
                        serde_json::to_vec(&vllm_refusal(streaming)).unwrap(),
                        "application/json",
                    ),
                    (
                        200,
                        output,
                        if streaming {
                            "text/event-stream"
                        } else {
                            "application/json"
                        },
                    ),
                ],
                Duration::ZERO,
            )
            .await;
            let f =
                Fixture::with_profile(&b.base, endpoint, 128 * 1024 * 1024, "vllm_admission_v1");
            let (a, m) = setup(&f);
            m.register(d(21), 2, true).unwrap();
            m.observe_request(
                &d(21),
                health::Class::new(16, health::Thinking::Disabled, false),
            )
            .unwrap()
            .success(None);
            assert_eq!(m.snapshot(&d(21)).unwrap().state, health::State::Ready);
            let c = controller(
                &f,
                a.clone(),
                m.clone(),
                &bounded(body, endpoint),
                streaming,
                Duration::from_secs(5),
            )
            .unwrap();
            assert!(
                matches!(c.run().await, Err(probes::ProbeError::Execution(Error::Upstream(e))) if e.execution == Execution::Rejected)
            );
            assert_eq!(b.calls.load(Ordering::SeqCst), 1);
            probe_counts(&a, 0);
            assert!(a.probe_for_group(&d(10)).unwrap().is_none());
            assert_eq!(m.snapshot(&d(20)).unwrap().state, health::State::Busy);
            assert_eq!(m.snapshot(&d(21)).unwrap().state, health::State::Busy);
            assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 0);
            let budget = a.probe_budget(&d(10)).unwrap().unwrap();
            assert_eq!(budget.used_attempts, 1);
            assert_eq!(budget.allocated_cost_microusd, 10);
            assert!(budget.last_completed.is_some());
            // A refused probe is completed, but never an automatic Ready/retry.
            tokio::time::sleep(Duration::from_millis(20)).await;
            c.run().await.unwrap();
            assert_eq!(b.calls.load(Ordering::SeqCst), 2);
            probe_counts(&a, 0);
            assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 1);
            assert!(!m.snapshot(&d(20)).unwrap().meets_native_floor(5));
            assert_eq!(a.probe_budget(&d(10)).unwrap().unwrap().used_attempts, 2);
            assert!(f
                .journal
                .recovery_page(None, 64)
                .unwrap()
                .records
                .is_empty());
        }
    }
}

#[tokio::test]
async fn response_completion_does_not_promote_ambiguous_refusals_or_admit_batches() {
    let mut partial = vllm_refusal(false);
    partial["id"] = json!("already-started");
    for (profile, endpoint, body, reply, content_type) in [
        (
            "open_ai",
            ProxyEndpoint::Chat,
            serde_json::from_slice(&chat()).unwrap(),
            vllm_refusal(false),
            "application/json",
        ),
        (
            "vllm_admission_v1",
            ProxyEndpoint::Completions,
            json!({"model":"public-model","prompt":["a","b"]}),
            vllm_refusal(false),
            "application/json",
        ),
        (
            "vllm_admission_v1",
            ProxyEndpoint::Chat,
            json!({"model":"public-model","messages":[{"role":"user","content":"hi"}],"n":2}),
            vllm_refusal(false),
            "application/json",
        ),
        (
            "vllm_admission_v1",
            ProxyEndpoint::Chat,
            serde_json::from_slice(&chat()).unwrap(),
            partial,
            "application/json",
        ),
        (
            "vllm_admission_v1",
            ProxyEndpoint::Chat,
            serde_json::from_slice(&chat()).unwrap(),
            vllm_refusal(false),
            "text/html",
        ),
    ] {
        let b = backend_raw(
            503,
            serde_json::to_vec(&reply).unwrap(),
            content_type,
            Duration::ZERO,
        )
        .await;
        let f = Fixture::with_profile(&b.base, endpoint, 128 * 1024 * 1024, profile);
        let (a, m) = setup(&f);
        let invalid_batch = (endpoint == ProxyEndpoint::Completions && body["prompt"].is_array())
            || body["n"].as_u64() == Some(2);
        let c = controller(
            &f,
            a.clone(),
            m,
            &bounded(body, endpoint),
            false,
            Duration::from_secs(5),
        );
        if invalid_batch {
            assert!(
                matches!(c, Err(probes::ProbeError::Execution(Error::Endpoint(mayhem_proxy::endpoint::Error::Request(e)))) if e.execution == Execution::NotDispatched)
            );
            probe_counts(&a, 0);
            assert_eq!(b.calls.load(Ordering::SeqCst), 0);
            continue;
        }
        let c = c.unwrap();
        assert!(
            matches!(c.run().await, Err(probes::ProbeError::Execution(Error::Upstream(e))) if e.execution == Execution::Unknown)
        );
        probe_counts(&a, 0);
        assert_eq!(b.calls.load(Ordering::SeqCst), 1);
        assert!(a
            .probe_budget(&d(10))
            .unwrap()
            .unwrap()
            .last_completed
            .is_some());
    }
}

#[tokio::test]
async fn upstream_refusal_observation_does_not_mint_customer_waivers_or_resubmit_paid_work() {
    let b = backend(503, vllm_refusal(false), Duration::ZERO).await;
    let f = Fixture::with_profile(
        &b.base,
        ProxyEndpoint::Chat,
        128 * 1024 * 1024,
        "vllm_admission_v1",
    );
    for (i, rail) in [ProxyRail::Fiat, ProxyRail::Tnk, ProxyRail::Tap]
        .into_iter()
        .enumerate()
    {
        let r = f.prepare(800 + i as u64, &chat(), rail);
        assert!(
            matches!(f.executor.execute_json(&r.invocation, &chat(), &Cancellation::default()).await,
            Err(Error::Upstream(e)) if e.execution == Execution::Rejected)
        );
        let saved = f.journal.recover(&r.invocation, r.attempt).unwrap();
        assert_eq!(saved.record.phase, Phase::Resolved);
        assert_eq!(
            saved.record.last_failure.unwrap().execution,
            Execution::Rejected
        );
        assert!(
            matches!(
                saved.record.resolution,
                Some(attempts::Resolution::NotExecuted { .. })
            ) && saved.result.is_none()
        );
        assert!(f
            .journal
            .waiver(&r.invocation, r.attempt)
            .unwrap()
            .is_none());
        assert!(f
            .executor
            .execute_json(&r.invocation, &chat(), &Cancellation::default())
            .await
            .is_err());
    }
    assert_eq!(b.calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn real_json_probes_verify_all_endpoints_without_customer_finance_or_invented_speed() {
    for (endpoint, body, response) in [
        (
            ProxyEndpoint::Chat,
            serde_json::from_slice(&chat()).unwrap(),
            answer(),
        ),
        (
            ProxyEndpoint::Completions,
            json!({"model":"public-model","prompt":"hi"}),
            json!({"id":"u","choices":[{"index":0,"text":"hello","finish_reason":"stop"}]}),
        ),
        (
            ProxyEndpoint::Responses,
            json!({"model":"public-model","input":"hi"}),
            json!({"id":"u","status":"completed","output":[{"id":"i","type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}]}),
        ),
        (
            ProxyEndpoint::Decisions,
            json!({"model":"public-model","state":"hi","questions":{"q":{"type":"noul","instructions":"hello?"}}}),
            json!({"id":"u","answers":{"q":{"type":"noul","noul":0.7}}}),
        ),
    ] {
        let backend = backend(200, response, Duration::ZERO).await;
        let f = Fixture::new(&backend.base, endpoint);
        let (a, m) = setup(&f);
        let body = bounded(body, endpoint);
        let c = controller(
            &f,
            a.clone(),
            m.clone(),
            &body,
            false,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(
            a.status(&d(20)).unwrap().state,
            capacity::Readiness::Checking
        );
        let result = c.run().await.unwrap();
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.bodies.lock().unwrap()[0]["model"], "upstream-model");
        probe_counts(&a, 0);
        assert_eq!(a.status(&d(20)).unwrap().available, 1);
        assert!(!m.snapshot(&d(20)).unwrap().meets_native_floor(5));
        assert!(a.probe_for_group(&d(10)).unwrap().is_none());
        assert_eq!(
            a.probe_budget(&d(10))
                .unwrap()
                .unwrap()
                .last_completed
                .unwrap()
                .evidence,
            result.evidence
        );
        assert!(f
            .journal
            .recovery_page(None, 64)
            .unwrap()
            .records
            .is_empty());
        assert!(f.journal.get(&result.probe).unwrap().is_none());
        assert!(matches!(
            c.run().await,
            Err(probes::ProbeError::Health(health::Error::RecoveryBusy))
        ));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn funded_probes_recover_spare_capacity_without_releasing_unknown_shared_work() {
    for alias in [false, true] {
        let backend = backend(200, answer(), Duration::ZERO).await;
        let f = Fixture::new(&backend.base, ProxyEndpoint::Chat);
        let (a, m) = setup(&f);
        let body = bounded(
            serde_json::from_slice(&chat()).unwrap(),
            ProxyEndpoint::Chat,
        );
        let c = controller(
            &f,
            a.clone(),
            m.clone(),
            &body,
            false,
            Duration::from_secs(5),
        )
        .unwrap();
        c.run().await.unwrap();
        assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 1);
        let route = if alias {
            m.register(d(21), 2, true).unwrap();
            a.configure_route_with_constraints(
                capacity::Route {
                    id: d(21),
                    group: d(10),
                    lane: capacity::Lane::Proxy,
                    max_concurrency: 2,
                },
                vec![d(11)],
            )
            .unwrap();
            a.bind_live(
                capacity::Scope::Route(d(21)),
                m.route_source(&d(21)).unwrap(),
            )
            .unwrap();
            m.observe_request(
                &d(21),
                health::Class::new(1, health::Thinking::Disabled, false),
            )
            .unwrap()
            .success(None);
            d(21)
        } else {
            d(20)
        };
        let reserved = a
            .reserve(
                &route,
                capacity::Work {
                    invocation: d(500),
                    request_hash: d(501),
                },
            )
            .unwrap();
        let dispatch = a.dispatch(&reserved).unwrap();
        let unknown = a.uncertain(dispatch).unwrap();
        assert_eq!(a.status(&d(20)).unwrap().available, 0);
        c.run().await.unwrap();
        if !alias {
            // The configured success threshold still applies; one good probe
            // must not immediately invent a second observed allowance.
            assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 1);
            assert_eq!(a.status(&d(20)).unwrap().available, 0);
            c.run().await.unwrap();
        }
        assert_eq!(a.status(&d(20)).unwrap().available, 1);
        assert_eq!(a.lease(&unknown.id).unwrap(), Some(unknown));
        for group in [10, 11] {
            assert_eq!(a.group_status(&d(group)).unwrap().occupied, 1);
        }
        assert!(a.probe_for_group(&d(10)).unwrap().is_none());
        let attempts = if alias { 2 } else { 3 };
        assert_eq!(
            a.probe_budget(&d(10)).unwrap().unwrap().used_attempts,
            attempts
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), attempts as usize);
        assert!(matches!(
            c.run().await,
            Err(probes::ProbeError::Health(health::Error::RecoveryBusy))
        ));
        assert_eq!(
            a.probe_budget(&d(10)).unwrap().unwrap().used_attempts,
            attempts
        );
        assert!(f
            .journal
            .recovery_page(None, 64)
            .unwrap()
            .records
            .is_empty());
    }
}

#[tokio::test]
async fn capacity_recovery_keeps_physical_ceilings_and_operator_budget_binding() {
    for blocked_by_budget in [false, true] {
        let backend = backend(200, answer(), Duration::ZERO).await;
        let f = Fixture::new(&backend.base, ProxyEndpoint::Chat);
        let (a, m) = setup(&f);
        let body = bounded(
            serde_json::from_slice(&chat()).unwrap(),
            ProxyEndpoint::Chat,
        );
        let c = controller(
            &f,
            a.clone(),
            m.clone(),
            &body,
            false,
            Duration::from_secs(5),
        )
        .unwrap();
        c.run().await.unwrap();
        let reserved = a
            .reserve(
                &d(20),
                capacity::Work {
                    invocation: d(510),
                    request_hash: d(511),
                },
            )
            .unwrap();
        let dispatch = a.dispatch(&reserved).unwrap();
        let unknown = a.uncertain(dispatch).unwrap();
        if blocked_by_budget {
            a.configure_probe_budget(
                &d(10),
                Budget {
                    max_attempts: 1,
                    max_cost_microusd: 10,
                    per_attempt_cost_microusd: 10,
                    renew_every_seconds: None,
                },
            )
            .unwrap();
            assert!(matches!(
                c.run().await,
                Err(probes::ProbeError::Execution(Error::Capacity(
                    capacity::Error::ProbeBudget
                )))
            ));
        } else {
            a.configure_allocation_group(d(11), 1).unwrap();
            assert!(matches!(
                c.run().await,
                Err(probes::ProbeError::Execution(Error::Capacity(
                    capacity::Error::Busy
                )))
            ));
        }
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert_eq!(a.probe_budget(&d(10)).unwrap().unwrap().used_attempts, 1);
        assert_eq!(a.lease(&unknown.id).unwrap(), Some(unknown));
        assert!(a.probe_for_group(&d(10)).unwrap().is_none());
        assert!(!m.snapshot(&d(20)).unwrap().recovery_in_progress);
    }
}

#[tokio::test]
async fn real_streaming_probes_share_tool_schema_and_terminal_validation_on_all_llm_endpoints() {
    for (endpoint, body, answer) in [
        (
            ProxyEndpoint::Chat,
            serde_json::from_slice(&stream_request()).unwrap(),
            sse(&[delta("hi", json!(null)), delta("", json!("stop"))], true),
        ),
        (
            ProxyEndpoint::Completions,
            json!({"model":"public-model","prompt":"hi","stream":true}),
            sse(
                &[json!({"id":"c","choices":[{"index":0,"text":"hello","finish_reason":"stop"}]})],
                true,
            ),
        ),
        (
            ProxyEndpoint::Responses,
            serde_json::from_slice(&response_fixture::body()).unwrap(),
            sse(&response_fixture::flow(r#"{"city":"Paris"}"#), false),
        ),
    ] {
        let backend = backend_raw(200, answer, "text/event-stream", Duration::ZERO).await;
        let f = Fixture::new(&backend.base, endpoint);
        let (a, m) = setup(&f);
        let c = controller(
            &f,
            a.clone(),
            m.clone(),
            &bounded(body, endpoint),
            true,
            Duration::from_secs(5),
        )
        .unwrap();
        c.run().await.unwrap();
        probe_counts(&a, 0);
        assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 1);
        assert!(!m.snapshot(&d(20)).unwrap().meets_native_floor(5));
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert!(f
            .journal
            .recovery_page(None, 64)
            .unwrap()
            .records
            .is_empty());
    }
}

#[tokio::test]
async fn probe_health_deadline_drains_same_json_or_stream_then_requires_fresh_health() {
    for streaming in [false, true] {
        let body = if streaming {
            sse(&[delta("hi", json!(null)), delta("", json!("stop"))], true)
        } else {
            serde_json::to_vec(&answer()).unwrap()
        };
        let backend = backend_raw(
            200,
            body,
            if streaming {
                "text/event-stream"
            } else {
                "application/json"
            },
            Duration::from_millis(500),
        )
        .await;
        let f = Fixture::new(&backend.base, ProxyEndpoint::Chat);
        let (a, m) = setup(&f);
        let body = bounded(
            serde_json::from_slice(&if streaming { stream_request() } else { chat() }).unwrap(),
            ProxyEndpoint::Chat,
        );
        let c = controller(
            &f,
            a.clone(),
            m.clone(),
            &body,
            streaming,
            Duration::from_millis(50),
        )
        .unwrap();
        let run = c.run();
        tokio::pin!(run);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    _ = &mut run => panic!("deadline abandoned the original exchange"),
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {
                        if m.snapshot(&d(20)).unwrap().reason == health::Reason::Unreachable { break; }
                    }
                }
            }
        }).await.unwrap();
        probe_counts(&a, 1);
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert_eq!(a.probe_budget(&d(10)).unwrap().unwrap().used_attempts, 1);
        assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 0);
        assert!(matches!(
            c.run().await,
            Err(probes::ProbeError::Health(health::Error::RecoveryBusy))
        ));
        assert!(
            matches!(tokio::time::timeout(Duration::from_secs(3), &mut run).await.unwrap(),
            Err(probes::ProbeError::Execution(Error::Upstream(f))) if f.code == Code::UpstreamTimeout)
        );
        probe_counts(&a, 0);
        assert!(a.probe_for_group(&d(10)).unwrap().is_none());
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        let view = m.snapshot(&d(20)).unwrap();
        assert_eq!(
            view.allowance, 0,
            "late completion must not advertise readiness"
        );
        assert!(!view.recovery_in_progress);
        assert!(a
            .probe_budget(&d(10))
            .unwrap()
            .unwrap()
            .last_completed
            .is_some());
        controller(
            &f,
            a.clone(),
            m.clone(),
            &body,
            streaming,
            Duration::from_secs(2),
        )
        .unwrap()
        .run()
        .await
        .unwrap();
        assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
        assert_eq!(a.status(&d(20)).unwrap().available, 1);
        assert_eq!(a.probe_budget(&d(10)).unwrap().unwrap().used_attempts, 2);
        assert!(f
            .journal
            .recovery_page(None, 64)
            .unwrap()
            .records
            .is_empty());
    }
}

#[tokio::test]
async fn abandoned_probe_after_health_deadline_retains_unknown_dispatch_across_restart() {
    let backend = backend(200, answer(), Duration::from_secs(60)).await;
    let f = Fixture::new(&backend.base, ProxyEndpoint::Chat);
    let (a, m) = setup(&f);
    let bytes = bounded(
        serde_json::from_slice(&chat()).unwrap(),
        ProxyEndpoint::Chat,
    );
    let c = controller(
        &f,
        a.clone(),
        m.clone(),
        &bytes,
        false,
        Duration::from_millis(100),
    )
    .unwrap();
    let mut run = Box::pin(c.run());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                _ = &mut run => panic!("deadline abandoned the original exchange"),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {
                    if m.snapshot(&d(20)).unwrap().reason == health::Reason::Unreachable { break; }
                }
            }
        }
    })
    .await
    .unwrap();
    drop(run);
    assert_eq!(
        m.snapshot(&d(20)).unwrap().reason,
        health::Reason::Unreachable
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    probe_counts(&a, 1);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(matches!(
        c.run().await,
        Err(probes::ProbeError::Execution(Error::Capacity(
            capacity::Error::InUse
        )))
    ));
    drop(c);
    drop(a);
    let (a, m) = setup(&f);
    assert_eq!(
        a.probe_for_group(&d(10)).unwrap().unwrap().phase,
        capacity::probes::ProbePhase::Uncertain
    );
    let c = controller(&f, a.clone(), m, &bytes, false, Duration::from_secs(5)).unwrap();
    assert!(matches!(
        c.run().await,
        Err(probes::ProbeError::Execution(Error::Capacity(
            capacity::Error::InUse
        )))
    ));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(a.probe_budget(&d(10)).unwrap().unwrap().used_attempts, 1);
}

#[tokio::test]
async fn late_invalid_json_releases_capacity_but_incomplete_sse_keeps_it() {
    for streaming in [false, true] {
        let body = if streaming {
            sse(&[delta("hi", json!(null)), delta("", json!("stop"))], false)
        } else {
            br#"{"not":"an answer"}"#.to_vec()
        };
        let backend = backend_raw(
            200,
            body,
            if streaming {
                "text/event-stream"
            } else {
                "application/json"
            },
            Duration::from_millis(300),
        )
        .await;
        let f = Fixture::new(&backend.base, ProxyEndpoint::Chat);
        let (a, m) = setup(&f);
        let body = bounded(
            serde_json::from_slice(&if streaming { stream_request() } else { chat() }).unwrap(),
            ProxyEndpoint::Chat,
        );
        let c = controller(
            &f,
            a.clone(),
            m.clone(),
            &body,
            streaming,
            Duration::from_millis(50),
        )
        .unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(5), c.run())
            .await
            .unwrap()
            .is_err());
        probe_counts(&a, if streaming { 1 } else { 0 });
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 0);
        assert!(!m.snapshot(&d(20)).unwrap().recovery_in_progress);
        let budget = a.probe_budget(&d(10)).unwrap().unwrap();
        assert_eq!(budget.used_attempts, 1);
        assert!(
            budget.last_completed.is_some() != streaming,
            "only completed synchronous JSON has terminal evidence here"
        );
    }
}

#[tokio::test]
async fn completed_invalid_or_refused_output_frees_probe_but_never_certifies_health() {
    for (status, response) in [
        (200, json!({"not":"an answer"})),
        (
            429,
            json!({"error":{"code":"rate_limit_exceeded","message":"private"}}),
        ),
    ] {
        let backend = backend(status, response, Duration::ZERO).await;
        let f = Fixture::new(&backend.base, ProxyEndpoint::Chat);
        let (a, m) = setup(&f);
        let bytes = bounded(
            serde_json::from_slice(&chat()).unwrap(),
            ProxyEndpoint::Chat,
        );
        let c = controller(
            &f,
            a.clone(),
            m.clone(),
            &bytes,
            false,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(c.run().await.is_err());
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        probe_counts(&a, 0);
        assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 0);
        assert!(a
            .probe_budget(&d(10))
            .unwrap()
            .unwrap()
            .last_completed
            .is_some());
        assert!(f
            .journal
            .recovery_page(None, 64)
            .unwrap()
            .records
            .is_empty());
    }
}

#[tokio::test]
async fn concurrent_demand_coalesces_to_one_operator_probe_and_missing_budget_never_sends() {
    let backend = backend(200, answer(), Duration::from_millis(100)).await;
    let f = Fixture::new(&backend.base, ProxyEndpoint::Chat);
    let (a, m) = setup(&f);
    let bytes = bounded(
        serde_json::from_slice(&chat()).unwrap(),
        ProxyEndpoint::Chat,
    );
    let c = controller(
        &f,
        a.clone(),
        m.clone(),
        &bytes,
        false,
        Duration::from_secs(5),
    )
    .unwrap();
    a.configure_probe_budget(
        &d(10),
        Budget {
            max_attempts: 0,
            max_cost_microusd: 0,
            per_attempt_cost_microusd: 10,
            renew_every_seconds: None,
        },
    )
    .unwrap();
    assert!(matches!(
        c.run().await,
        Err(probes::ProbeError::Execution(Error::Capacity(
            capacity::Error::ProbeBudget
        )))
    ));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    a.configure_probe_budget(
        &d(10),
        Budget {
            max_attempts: 3,
            max_cost_microusd: 30,
            per_attempt_cost_microusd: 10,
            renew_every_seconds: None,
        },
    )
    .unwrap();
    let (one, two) = tokio::join!(c.run(), c.run());
    assert!(one.is_ok() ^ two.is_ok());
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(a.probe_budget(&d(10)).unwrap().unwrap().used_attempts, 1);
    assert!(controller(&f, a, m, &chat(), false, Duration::from_secs(5)).is_err());
}

#[tokio::test]
async fn vllm_error_inside_a_started_stream_is_not_http_admission_evidence() {
    let bytes = sse(&[vllm_refusal(false)], true);
    let b = backend_raw(200, bytes, "text/event-stream", Duration::ZERO).await;
    let f = Fixture::with_profile(
        &b.base,
        ProxyEndpoint::Chat,
        128 * 1024 * 1024,
        "vllm_admission_v1",
    );
    let (a, m) = setup(&f);
    let mut body: Value = serde_json::from_slice(&chat()).unwrap();
    body["stream"] = json!(true);
    let c = controller(
        &f,
        a.clone(),
        m,
        &bounded(body, ProxyEndpoint::Chat),
        true,
        Duration::from_secs(5),
    )
    .unwrap();
    assert!(
        matches!(c.run().await, Err(probes::ProbeError::Execution(Error::Decoder(mayhem_proxy::worker::Error::Upstream(e)))) if e.execution == Execution::Unknown)
    );
    probe_counts(&a, 0);
    assert_eq!(b.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn completed_invalid_probe_releases_capacity_without_health_then_recovers() {
    for streaming in [false, true] {
        let bad = if streaming {
            sse(
                &[json!({"choices":[{"index":9,"delta":{"content":"bad"}}]})],
                true,
            )
        } else {
            b"invalid json".to_vec()
        };
        let good = if streaming {
            sse(
                &[delta("hello", Value::Null), delta("", json!("stop"))],
                true,
            )
        } else {
            serde_json::to_vec(&answer()).unwrap()
        };
        let mime = if streaming {
            "text/event-stream"
        } else {
            "application/json"
        };
        let b = backend_sequence(vec![(200, bad, mime), (200, good, mime)], Duration::ZERO).await;
        let f = Fixture::new(&b.base, ProxyEndpoint::Chat);
        let (a, m) = setup(&f);
        let bytes = bounded(
            serde_json::from_slice(&if streaming { stream_request() } else { chat() }).unwrap(),
            ProxyEndpoint::Chat,
        );
        let c = controller(
            &f,
            a.clone(),
            m.clone(),
            &bytes,
            streaming,
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(c.run().await.is_err());
        probe_counts(&a, 0);
        assert!(a.probe_for_group(&d(10)).unwrap().is_none());
        assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 0);
        let budget = a.probe_budget(&d(10)).unwrap().unwrap();
        assert_eq!(budget.used_attempts, 1);
        assert_eq!(budget.allocated_cost_microusd, 10);
        assert!(budget.last_completed.is_some());
        // The original response remains invalid, with no financial journal entry.
        assert!(f
            .journal
            .recovery_page(None, 64)
            .unwrap()
            .records
            .is_empty());
        tokio::time::sleep(Duration::from_millis(150)).await;
        c.run().await.unwrap();
        assert_eq!(b.calls.load(Ordering::SeqCst), 2);
        probe_counts(&a, 0);
        assert!(m.snapshot(&d(20)).unwrap().allowance > 0);
    }
}

#[tokio::test]
async fn oversized_probe_requires_real_terminal_evidence_and_preserves_it_on_reopen() {
    for (streaming, tail, ended) in [
        (false, "", true),
        (true, "data: [DONE]\n\n", true),
        (true, "", false),
        (true, "data: [DONE]\n", false),
        (true, "data: text\ndata: [DONE]\n\n", false),
    ] {
        for transport_limit in [false, true] {
            let body = if streaming {
                format!("data: {}\n\n{tail}", "x".repeat(4096)).into_bytes()
            } else {
                serde_json::to_vec(&json!({"oversized":"x".repeat(4096)})).unwrap()
            };
            let b = backend_raw(
                200,
                body,
                if streaming {
                    "text/event-stream"
                } else {
                    "application/json"
                },
                Duration::ZERO,
            )
            .await;
            let mut config: ConnectionConfig = serde_json::from_value(json!({"schema_version":1,"id":"fixture","revision":1,"base_url":b.base,"network":{"mode":"pinned","networks":["127.0.0.1/32"],"allow_http":true},"paths":{"chat_completions":"chat/completions"},"error_profile":"open_ai"})).unwrap();
            if transport_limit {
                config.limits.max_response_bytes = 1024;
            }
            let f = Fixture::with_connection_limits(
                config,
                ProxyEndpoint::Chat,
                128 * 1024 * 1024,
                "upstream-model".into(),
                Limits {
                    request_bytes: 1024 * 1024,
                    response_bytes: 1024,
                    choices: 8,
                    tools: 16,
                    questions: 16,
                    decision_options: 32,
                },
            );
            let (a, m) = setup(&f);
            let bytes = bounded(
                serde_json::from_slice(&if streaming { stream_request() } else { chat() }).unwrap(),
                ProxyEndpoint::Chat,
            );
            let c = controller(
                &f,
                a.clone(),
                m.clone(),
                &bytes,
                streaming,
                Duration::from_secs(5),
            )
            .unwrap();
            assert!(c.run().await.is_err());
            probe_counts(&a, if ended { 0 } else { 1 });
            assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 0);
            assert_eq!(
                a.probe_budget(&d(10))
                    .unwrap()
                    .unwrap()
                    .last_completed
                    .is_some(),
                ended
            );
            assert!(f
                .journal
                .recovery_page(None, 64)
                .unwrap()
                .records
                .is_empty());
            drop(c);
            drop(a);
            let (a, m) = setup(&f);
            probe_counts(&a, if ended { 0 } else { 1 });
            assert_eq!(a.probe_budget(&d(10)).unwrap().unwrap().used_attempts, 1);
            assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 0);
            if !ended {
                let c = controller(&f, a.clone(), m, &bytes, streaming, Duration::from_secs(5))
                    .unwrap();
                assert!(matches!(
                    c.run().await,
                    Err(probes::ProbeError::Execution(Error::Capacity(
                        capacity::Error::InUse
                    )))
                ));
            }
            assert_eq!(b.calls.load(Ordering::SeqCst), 1);
        }
    }
}

#[tokio::test]
async fn invalid_completed_measured_probe_releases_shared_group_for_another_route() {
    let invalid = sse(
        &[json!({"choices":[{"index":9,"delta":{"content":"bad"}}]})],
        true,
    );
    let b = backend_raw(200, invalid, "text/event-stream", Duration::ZERO).await;
    let f = Fixture::new(&b.base, ProxyEndpoint::Chat);
    let source = super::native_execution::source(&f);
    let (a, m) = setup_measured(&f, source.digest().clone());
    let bytes = bounded(
        serde_json::from_slice(&stream_request()).unwrap(),
        ProxyEndpoint::Chat,
    );
    let c = controller(
        &f,
        a.clone(),
        m.clone(),
        &bytes,
        true,
        Duration::from_secs(5),
    )
    .unwrap()
    .with_tokenizer(source)
    .unwrap();
    assert!(c.run().await.is_err());
    probe_counts(&a, 0);
    // A distinct configured route sharing the same upstream can probe again.
    a.configure_route_with_constraints(
        capacity::Route {
            id: d(21),
            group: d(10),
            lane: capacity::Lane::Proxy,
            max_concurrency: 2,
        },
        vec![d(11)],
    )
    .unwrap();
    let previous = a
        .probe_budget(&d(10))
        .unwrap()
        .unwrap()
        .last_completed
        .unwrap()
        .probe;
    let specification = capacity::probes::Specification {
        route: d(21),
        budget_group: d(10),
        request_hash: d(99),
        connection_digest: f.connection.fingerprint().clone(),
        connection_revision: 1,
        recipe_digest: f.adapter.recipe_hash().clone(),
    };
    let permit = a.reserve_probe(specification).unwrap();
    assert_ne!(permit.probe().id, previous);
    assert_eq!(a.group_status(&d(10)).unwrap().occupied, 1);
    a.cancel_prepared_probe(&permit.probe().id).unwrap();
    assert_eq!(m.snapshot(&d(20)).unwrap().allowance, 0);
}
