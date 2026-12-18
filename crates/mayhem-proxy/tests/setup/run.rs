use super::*;
use mayhem_proxy::{
    attempts, capacity, managed,
    setup::{
        LaunchBinding, LifecycleObservation, ProcessObservation, RunFuture, RunLifecycle,
        RunTemplate,
    },
    signing::Authority,
};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};

struct Host {
    retained: Mutex<Option<LaunchBinding>>,
    installs: AtomicUsize,
    mode: Mutex<&'static str>,
}
impl Host {
    fn new() -> Self {
        Self {
            retained: Mutex::new(None),
            installs: AtomicUsize::new(0),
            mode: Mutex::new("normal"),
        }
    }
}
impl RunLifecycle for Host {
    fn binding(
        &self,
        identity: &attempts::Identity,
        path: &Path,
        digest: &Digest,
    ) -> mayhem_proxy::setup::Result<LaunchBinding> {
        Ok(LaunchBinding {
            schema_version: 1,
            authority_digest: d(60),
            child_name: format!(
                "provider-proxy-{}-{}",
                identity.controller_pubkey.as_str(),
                &blake3::hash(path.parent().unwrap().as_os_str().as_encoded_bytes()).to_hex()[..16]
            ),
            child_config_hash: digest.clone(),
        })
    }
    fn inspect<'a>(&'a self, binding: &'a LaunchBinding) -> RunFuture<'a, LifecycleObservation> {
        Box::pin(async move {
            let mode = *self.mode.lock().unwrap();
            if mode == "offline" {
                return Err(Error::RunUnavailable);
            }
            let retained = self.retained.lock().unwrap();
            let matches = retained
                .as_ref()
                .map(|v| v == binding && mode != "mismatch");
            Ok(LifecycleObservation {
                schema_version: 1,
                name: binding.child_name.clone(),
                state: match matches {
                    None => "missing",
                    Some(true) => "matched",
                    Some(false) => "mismatch",
                }
                .into(),
                persistent: matches.is_some(),
                config_matches: matches,
                lifecycle: matches.map(|_| ProcessObservation {
                    running: !matches!(mode, "stopped" | "stopped-ack-lost"),
                    pid: None,
                    restart_pending: false,
                    restarts: 0,
                    crash_loop: false,
                }),
            })
        })
    }
    fn retire<'a>(&'a self, binding: &'a LaunchBinding) -> RunFuture<'a, ()> {
        Box::pin(async move {
            assert_eq!(self.retained.lock().unwrap().take().as_ref(), Some(binding));
            if matches!(
                *self.mode.lock().unwrap(),
                "retire-ack-lost" | "stopped-ack-lost"
            ) {
                return Err(Error::RunUnavailable);
            }
            Ok(())
        })
    }
    fn install<'a>(
        &'a self,
        binding: &'a LaunchBinding,
        path: &'a Path,
        digest: &'a Digest,
    ) -> RunFuture<'a, ()> {
        Box::pin(async move {
            // Validate real loader and durable intent before simulated ACK loss.
            let prepared = managed::Prepared::load_supervised_pinned(path, digest).unwrap();
            assert_eq!(
                &self.binding(prepared.identity(), path, digest).unwrap(),
                binding
            );
            assert!(path.parent().unwrap().join("wizard-run.json").is_file());
            if *self.mode.lock().unwrap() == "reject" {
                return Err(Error::RunPrerequisite);
            }
            self.installs.fetch_add(1, Ordering::SeqCst);
            *self.retained.lock().unwrap() = Some(binding.clone());
            Err(Error::RunUnavailable)
        })
    }
}
fn template(f: &Fixture) -> RunTemplate {
    let schedule = json!({"interval_ms":1000,"page_pause_ms":1,"retry_initial_ms":100,"retry_max_ms":1000,"jitter_percent":0});
    let pool = mayhem_proxy::worker::host::PoolLimits {
        max_children: 2,
        max_buffer_bytes: 64 * 1024 * 1024,
        startup_timeout: Duration::from_secs(5),
        processing_timeout: Duration::from_secs(3),
    };
    private(
        &f.dir.path().join("bridge-token"),
        b"synthetic-bridge-token\n",
    );
    serde_json::from_value(json!({"schema_version":1,"bridge":{"url":"ws://127.0.0.1:1","token_file":f.dir.path().join("bridge-token"),"operation_timeout_ms":5000,"frame_bytes":65536,"queue_events":16,"queue_bytes":2097152,"logical_message_bytes":4194304},
        "health":{"max_routes":8,"max_classes_per_route":8,"evidence_ttl_ms":60000,"successes_to_increase":2,"bad_samples_to_reduce":2,"latency_baseline_samples":3,"latency_multiplier":4,"latency_increase_ms":1000,"min_native_tok_s":5,"recovery":schedule},
        "limits":{"max_groups":8,"max_routes":8,"max_leases":16,"tokenizer_bytes":4194304,"tokenizer_workers":4,"financial_reads":4,"sessions":8,"registrations":8,"observation_ms":50,"recovery_interval_ms":50,
            "serving":{"sessions":4,"per_buyer":2,"outbound_messages":16,"outbound_bytes":4194304,"control_wait":Duration::from_secs(5),"proposals":{"pending":4,"per_buyer":2,"request_bytes":65536,"total_request_bytes":131072,"storage_operations":4,"unsigned_lifetime":Duration::from_secs(30)}},
            "worker":pool,"recovery_worker":pool,"settlement_worker":pool,"journal":{"max_records":50,"max_unfinished":16,"closed_retention_ms":1000,"max_payload_bytes":134217728},"maintenance":{"page_size":4,"schedule":schedule}},
        "tokenizer":null,"allow_recovery_probes":true})).unwrap()
}
fn identity(f: &Fixture) -> attempts::Identity {
    attempts::Identity {
        network_id: f.input.network.network_id.clone(),
        msb_bootstrap: Digest::new(&f.input.network.msb_bootstrap).unwrap(),
        subnet_bootstrap: Digest::new(&f.input.network.subnet_bootstrap).unwrap(),
        controller_pubkey: f.input.provider_pubkey.clone(),
    }
}
fn limits() -> capacity::Limits {
    capacity::Limits {
        max_groups: 8,
        max_routes: 8,
        max_leases: 16,
        max_evidence_age: Duration::from_secs(60),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn two_setup_run_plans_and_open_controllers_keep_independent_stores_and_budgets() {
    let mut first = publication::owned(ProxyEndpoint::Decisions, 122);
    let peer = publication::Peer::start(&mut first).await;
    let mut second = publication::owned(ProxyEndpoint::Decisions, 122);
    second.input.network = first.input.network.clone();
    let mut profile = super::flow::config(&second).profile;
    profile.upstream_model = "second-runtime".into();
    if let mayhem_proxy::setup::ProfileMarket::CreateMarket { slug, model } = &mut profile.market {
        *slug = "second-runtime".into();
        model.model_id = "second-runtime".into();
    }
    profile.membership.capacity_group = d(72).as_str().into();
    profile.sequence = 3;
    second.input = profile.prepare().unwrap();
    let root = first.dir.path().join("proxy-setup");
    private_directory(&root);
    let mut backends = Vec::new();
    let mut providers = Vec::new();
    let mut plans = Vec::new();
    for (index, (name, fixture)) in [("alpha", &mut first), ("beta", &mut second)]
        .into_iter()
        .enumerate()
    {
        let bundle = root.join(name);
        private_directory(&bundle);
        fixture.store = bundle.join("state");
        private_directory(&fixture.store);
        private_directory(&bundle.join("runtime"));
        private_directory(&bundle.join("worker"));
        backends.push(probes::backend(
            fixture,
            200,
            serde_json::to_vec(&json!({"id":"u","answers":{"q":{"type":"noul","noul":0.7}}}))
                .unwrap(),
            false,
            Duration::ZERO,
        ));
        let mut probe = probes::plan(
            fixture,
            json!({"model":"public-model","state":"synthetic","questions":{"q":{"type":"noul","instructions":"hello?"}}}),
        );
        probe.scope.capacity_file = bundle.join("runtime/capacity.redb");
        probe.worker_directory = bundle.join("worker");
        probe.scope.route = d(70 + index as u8);
        probe.scope.connection_group =
            Digest::new(&fixture.input.membership.capacity_group).unwrap();
        let created = fixture.store().create(fixture.input.clone()).unwrap();
        let checked = fixture.store().check(created.revision).unwrap();
        let checked = fixture
            .store()
            .probe(checked.revision, probe.clone())
            .await
            .unwrap();
        assert_eq!(checked.probe_status, "protocol_validated");
        let publication = fixture
            .store()
            .publication_plan(checked.revision, false)
            .unwrap();
        let permit = if index == 0 {
            Some(peer.permit(&publication, "fiat").await)
        } else {
            None
        };
        let published = fixture
            .store()
            .publish(
                checked.revision,
                &peer.rpc(),
                5000,
                publication
                    .authorize(&publication::signer(122), permit)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            published.publication_status,
            "canonical_operations_confirmed"
        );
        let host = Host::new();
        let plan = fixture
            .store()
            .run_plan(
                published.revision,
                template(fixture),
                probe.clone(),
                &peer.rpc(),
                &host,
            )
            .unwrap();
        assert_eq!(plan.probe_budget.max_attempts, 2);
        let report = fixture
            .store()
            .start_run(
                published.revision,
                template(fixture),
                probe,
                &peer.rpc(),
                &plan.plan_digest,
                &host,
            )
            .await
            .unwrap();
        assert_eq!(report.state, "installed");
        let config_path = fixture.store.join(format!(
            "wizard-managed-{}.json",
            plan.config_digest.as_str()
        ));
        let prepared =
            managed::Prepared::load_supervised_pinned(&config_path, &plan.config_digest).unwrap();
        let signer = Arc::new(
            Authority::from_unlocked_wallet(publication::signer(122), identity(fixture)).unwrap(),
        );
        providers.push(prepared.open(signer).unwrap());
        plans.push(plan);
    }
    assert_ne!(plans[0].launch.child_name, plans[1].launch.child_name);
    assert_ne!(
        plans[0].launch.child_config_hash,
        plans[1].launch.child_config_hash
    );
    assert_ne!(plans[0].config_digest, plans[1].config_digest);
    assert_eq!(providers.len(), 2);
    assert_eq!(peer.call("status", json!({})).await["permits"], 1);
    drop(providers);
    for (name, fixture) in [("alpha", &first), ("beta", &second)] {
        let authority = capacity::Authority::open(
            root.join(name).join("runtime/capacity.redb"),
            identity(fixture),
            limits(),
        )
        .unwrap();
        let group = Digest::new(&fixture.input.membership.capacity_group).unwrap();
        let budget = authority.probe_budget(&group).unwrap().unwrap();
        assert_eq!(budget.used_attempts, 1);
        assert_eq!(budget.allocated_cost_microusd, 10);
    }
    drop(backends);
    peer.close().await;
}
// Fixture for a declaration already authored by the separately tested Store flow.
// Exercise the actual managed-loader/run boundary without a second registry server.
fn signed_declaration(f: &Fixture) -> mayhem_proxy::declaration::Signed {
    use mayhem_proxy::{declaration, registry::Support};
    let review = f.store().inspect().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let signed = Authority::from_unlocked_wallet(publication::signer(122), identity(f))
        .unwrap()
        .declare_data_handling(declaration::Body {
            schema_version: 1,
            subject: declaration::Subject::new(
                review.network.clone(),
                &review.offers[0],
                &review.membership,
            )
            .unwrap(),
            revision: 1,
            issued_at_ms: now,
            expires_at_ms: now + 60000,
            claims: vec![declaration::Claim {
                field_id: "privacy.training".into(),
                schema_revision: 1,
                definition_digest: d(9),
                status: Support::Unknown,
                value: None,
            }],
        })
        .unwrap();
    let mut plan = json!({"schema_version":1,"draft_id":review.draft_id,"draft_revision":review.revision,
        "registry_release_id":"11111111-1111-4111-8111-111111111111","registry_release_hash":d(8),"body":signed.body});
    let bytes = mayhem_proto::stable_json_bytes(&plan).unwrap();
    let mut digest = blake3::Hasher::new_derive_key("mayhem/proxy/setup-data-handling-plan/v1");
    digest.update(&(bytes.len() as u64).to_le_bytes());
    digest.update(&bytes);
    plan["plan_digest"] = json!(digest.finalize().to_hex().to_string());
    private(
        &f.store.join("wizard-declaration-signed.json"),
        &serde_json::to_vec(&json!({"schema_version":1,"plan":plan,"signed":signed})).unwrap(),
    );
    signed
}
#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "requires isolated native Windows private NTFS fixture parent"
)]
async fn run_exact_canonical_publication_lost_ack_restart_and_spent_budget() {
    let mut f = publication::owned(ProxyEndpoint::Decisions, 122);
    let peer = publication::Peer::start(&mut f).await;
    let backend = probes::backend(
        &mut f,
        200,
        serde_json::to_vec(&json!({"id":"u","answers":{"q":{"type":"noul","noul":0.7}}})).unwrap(),
        false,
        Duration::ZERO,
    );
    let probe = || {
        probes::plan(
            &f,
            json!({"model":"public-model","state":"synthetic","questions":{"q":{"type":"noul","instructions":"hello?"}}}),
        )
    };
    let host = Host::new();
    let created = f.store().create(f.input.clone()).unwrap();
    let checked = f.store().check(created.revision).unwrap();
    assert!(matches!(
        f.store()
            .run_plan(checked.revision, template(&f), probe(), &peer.rpc(), &host),
        Err(Error::RunPrerequisite)
    ));
    let checked = f.store().probe(checked.revision, probe()).await.unwrap();
    assert_eq!(checked.probe_status, "protocol_validated");
    let publication = f.store().publication_plan(checked.revision, false).unwrap();
    let permit = peer.permit(&publication, "fiat").await;
    let published = f
        .store()
        .publish(
            checked.revision,
            &peer.rpc(),
            10000,
            publication
                .authorize(&publication::signer(122), Some(permit))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        published.publication_status,
        "canonical_operations_confirmed"
    );
    let plan = f
        .store()
        .run_plan(
            published.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &host,
        )
        .unwrap();
    assert_eq!(plan.probe_budget, probe().budget);
    let original_plan = plan;
    let draft_before = std::fs::read(f.store.join("draft.json")).unwrap();
    let declaration = signed_declaration(&f);
    let plan = f
        .store()
        .run_plan(
            published.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &host,
        )
        .unwrap();
    assert_ne!(plan.config_digest, original_plan.config_digest);
    assert_eq!(plan.data_handling.len(), 1);
    assert_eq!(plan.data_handling[0].signature, declaration.signature);
    assert!(matches!(
        f.store()
            .start_run(
                published.revision,
                template(&f),
                probe(),
                &peer.rpc(),
                &original_plan.plan_digest,
                &host
            )
            .await,
        Err(Error::RunConflict)
    ));
    assert_eq!(
        draft_before,
        std::fs::read(f.store.join("draft.json")).unwrap()
    );
    assert!(!f.store.join("wizard-run.json").exists());
    let before = capacity::Authority::open_existing(
        f.dir.path().join("capacity.redb"),
        identity(&f),
        limits(),
    )
    .unwrap()
    .probe_budget(&d(2))
    .unwrap()
    .unwrap();
    assert_eq!(before.used_attempts, 1);
    assert!(matches!(
        f.store()
            .start_run(
                published.revision,
                template(&f),
                probe(),
                &peer.rpc(),
                &d(99),
                &host
            )
            .await,
        Err(Error::RunConflict)
    ));
    assert_eq!(host.installs.load(Ordering::SeqCst), 0);
    *host.mode.lock().unwrap() = "reject";
    assert!(matches!(
        f.store()
            .start_run(
                published.revision,
                template(&f),
                probe(),
                &peer.rpc(),
                &plan.plan_digest,
                &host
            )
            .await,
        Err(Error::RunPrerequisite)
    ));
    assert_eq!(f.store().inspect_run().unwrap().unwrap().state, "missing");
    assert_eq!(host.installs.load(Ordering::SeqCst), 0);
    *host.mode.lock().unwrap() = "normal";
    let installed = f
        .store()
        .start_run(
            published.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &plan.plan_digest,
            &host,
        )
        .await
        .unwrap();
    assert_eq!(installed.state, "installed");
    let configured: Value = serde_json::from_slice(
        &std::fs::read(f.store.join(format!(
            "wizard-managed-{}.json",
            plan.config_digest.as_str()
        )))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        configured["routes"][0]["data_handling"][0]["signature"],
        declaration.signature
    );
    assert!(!installed.capacity_advertised_by_setup);
    assert_eq!(host.installs.load(Ordering::SeqCst), 1);
    assert_eq!(
        configured["routes"][0]["declaration_source"]["draft_id"],
        json!(published.draft_id)
    );
    // The same installed process watches new signed metadata; renewal/withdrawal
    // cannot change the immutable configuration or relaunch/reset its budgets.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let withdrawal = f
        .store()
        .plan_declaration_withdrawal(published.revision, 1, now, now + 120000)
        .unwrap();
    f.store()
        .confirm_data_handling(
            published.revision,
            &withdrawal.plan.plan_digest,
            &Authority::from_unlocked_wallet(publication::signer(122), identity(&f)).unwrap(),
            now,
        )
        .unwrap();
    let recovered_plan = f
        .store()
        .run_plan(
            published.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &host,
        )
        .unwrap();
    assert_eq!(recovered_plan.plan_digest, plan.plan_digest);
    assert_eq!(recovered_plan.config_digest, plan.config_digest);
    assert_eq!(
        draft_before,
        std::fs::read(f.store.join("draft.json")).unwrap()
    );
    let report = f.store().recover_run(&host).await.unwrap();
    assert_eq!(report.plan.plan_digest, plan.plan_digest);
    f.store()
        .start_run(
            published.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &plan.plan_digest,
            &host,
        )
        .await
        .unwrap();
    assert_eq!(host.installs.load(Ordering::SeqCst), 1);
    *host.mode.lock().unwrap() = "stopped";
    let report = Store::open(&f.store)
        .unwrap()
        .recover_run(&host)
        .await
        .unwrap();
    assert_eq!(report.state, "installed");
    assert!(!report.observation.unwrap().lifecycle.unwrap().running);
    *host.mode.lock().unwrap() = "mismatch";
    assert_eq!(
        f.store().recover_run(&host).await.unwrap().state,
        "conflict"
    );
    *host.mode.lock().unwrap() = "offline";
    assert_eq!(
        f.store().recover_run(&host).await.unwrap().state,
        "unavailable"
    );
    *host.mode.lock().unwrap() = "normal";
    let path = f.store.join(format!(
        "wizard-managed-{}.json",
        plan.config_digest.as_str()
    ));
    let bytes = std::fs::read(&path).unwrap();
    for _ in 0..2 {
        let prepared =
            managed::Prepared::load_supervised_pinned(&path, &plan.config_digest).unwrap();
        let signer = Arc::new(
            Authority::from_unlocked_wallet(publication::signer(122), prepared.identity().clone())
                .unwrap(),
        );
        let provider = prepared.open(signer).unwrap();
        assert_eq!(
            provider.route_status(&d(50)).unwrap().1.available,
            0,
            "restart health must remain unknown"
        );
        drop(provider);
        let after = capacity::Authority::open_existing(
            f.dir.path().join("capacity.redb"),
            identity(&f),
            limits(),
        )
        .unwrap()
        .probe_budget(&d(2))
        .unwrap()
        .unwrap();
        assert_eq!(
            after, before,
            "same original cumulative budget after managed restart"
        );
    }
    let mut config: Value = serde_json::from_slice(&bytes).unwrap();
    config["connections"][0]["probe_budget"]["max_attempts"] = json!(99);
    private(&path, &serde_json::to_vec(&config).unwrap());
    assert!(managed::Prepared::load_supervised_pinned(&path, &plan.config_digest).is_err());
    assert!(matches!(
        f.store().recover_run(&host).await,
        Err(Error::RunConflict)
    ));
    private(&path, &bytes);
    let connection_original = std::fs::read(&f.input.connection_file).unwrap();
    let mut changed: Value = serde_json::from_slice(&connection_original).unwrap();
    changed["revision"] = json!(2);
    private(
        &f.input.connection_file,
        &serde_json::to_vec(&changed).unwrap(),
    );
    assert!(
        managed::Prepared::load_supervised_pinned(&path, &plan.config_digest).is_err(),
        "mutable external config must preserve exact fingerprint"
    );
    private(&f.input.connection_file, &connection_original);
    // Changed editable draft does not relaunch or replace the retained original.
    let observed = f
        .store()
        .admission_check(published.revision, &peer.rpc(), 10000)
        .await
        .unwrap();
    let mut next = f.input.clone();
    next.sequence = observed.admission.as_ref().unwrap().next_sequence.unwrap();
    next.offers[0].revision += 1;
    next.offers[0].per_request_au += 1;
    let edited = f.store().update(observed.revision, next).unwrap();
    let recovered = f.store().recover_run(&host).await.unwrap();
    assert!(!recovered.for_current_configuration);
    assert_eq!(recovered.plan.plan_digest, plan.plan_digest);
    let checked = f.store().check(edited.revision).unwrap();
    assert_eq!(
        checked.probe_status, "protocol_validated",
        "commercial changes reuse original protocol proof"
    );
    let prices = f.store().publication_plan(checked.revision, true).unwrap();
    let repriced = f
        .store()
        .publish(
            checked.revision,
            &peer.rpc(),
            10000,
            prices.authorize(&publication::signer(122), None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        repriced.publication_status,
        "canonical_operations_confirmed"
    );
    let same = f
        .store()
        .run_plan(repriced.revision, template(&f), probe(), &peer.rpc(), &host)
        .unwrap();
    assert_eq!(
        same.plan_digest, plan.plan_digest,
        "original reviewed process identity remains immutable"
    );
    assert_eq!(same.config_digest, plan.config_digest);
    assert!(
        f.store()
            .inspect_run()
            .unwrap()
            .unwrap()
            .for_current_configuration
    );
    let repriced_run = f
        .store()
        .start_run(
            repriced.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &plan.plan_digest,
            &host,
        )
        .await
        .unwrap();
    assert!(repriced_run.for_current_configuration);
    let mut different_limits = template(&f);
    different_limits.limits.sessions += 1;
    assert!(
        matches!(
            f.store().run_plan(
                repriced.revision,
                different_limits,
                probe(),
                &peer.rpc(),
                &host
            ),
            Err(Error::RunConflict)
        ),
        "commercial update cannot replace execution policy"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        bytes,
        "installed config remains unchanged"
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(host.installs.load(Ordering::SeqCst), 1);
    let capacity = f.dir.path().join("capacity.redb");
    std::fs::rename(&capacity, f.dir.path().join("capacity-original.redb")).unwrap();
    let prepared = managed::Prepared::load_supervised_pinned(&path, &plan.config_digest).unwrap();
    let signer = Arc::new(
        Authority::from_unlocked_wallet(publication::signer(122), prepared.identity().clone())
            .unwrap(),
    );
    assert!(prepared.open(signer).is_err());
    assert!(!capacity.exists(), "missing state is not recreated");
    if let Some(path) = std::env::var_os("MAYHEM_SETUP_RUN_EVIDENCE") {
        std::fs::write(path,serde_json::to_vec_pretty(&json!({"schema_version":1,"fixture":"actual_canonical_publication_worker_and_managed_runtime_with_lifecycle_ack_loss_double","installed":installed,"recovered":recovered,"upstream_calls":1,"installs":1,"budget":before,"missing_capacity_refused":true})).unwrap()).unwrap()
    }
    peer.close().await;
}

#[test]
#[cfg_attr(
    windows,
    ignore = "requires isolated native Windows private NTFS fixture parent"
)]
fn run_existing_capacity_refuses_missing_empty_or_unrelated_database() {
    let f = Fixture::new(ProxyEndpoint::Decisions);
    let path = f.dir.path().join("capacity.redb");
    assert!(capacity::Authority::open_existing(&path, identity(&f), limits()).is_err());
    assert!(!path.exists());
    private(&path, b"");
    assert!(capacity::Authority::open_existing(&path, identity(&f), limits()).is_err());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    std::fs::remove_file(&path).unwrap();
    let db = redb::Database::create(&path).unwrap();
    drop(db);
    #[cfg(unix)]
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(capacity::Authority::open_existing(&path, identity(&f), limits()).is_err());
}

#[path = "../support/exchange_bridge.rs"]
mod bridge;

/// Explicit portable binary paths. Local synthetic wallet, canonical fixture,
/// decoder worker and protocol bridge double; no real funds or upstream service.
#[tokio::test]
#[ignore = "requires explicitly built MAYHEM_SETUP_CLI_BINARY and MAYHEM_SETUP_DAEMON_BINARY"]
async fn run_cli_real_supervisor_publication_restart() {
    use std::process::Stdio;
    use tokio::process::Command;
    let binary = PathBuf::from(std::env::var_os("MAYHEM_SETUP_CLI_BINARY").expect("CLI binary"));
    let daemon =
        PathBuf::from(std::env::var_os("MAYHEM_SETUP_DAEMON_BINARY").expect("daemon binary"));
    let mut f = publication::owned(ProxyEndpoint::Decisions, 123);
    let peer = publication::Peer::start(&mut f).await;
    let backend = probes::backend(
        &mut f,
        200,
        serde_json::to_vec(&json!({"id":"u","answers":{"q":{"type":"noul","noul":0.7}}})).unwrap(),
        false,
        Duration::ZERO,
    );
    let bridge = bridge::Bridge::start(d(71).as_str(), f.input.provider_pubkey.as_str()).await;
    let mut probe = probes::plan(
        &f,
        json!({"model":"public-model","state":"synthetic","questions":{"q":{"type":"noul","instructions":"hello?"}}}),
    );
    if let Some(install) = cli_assets::installed_root() {
        assert_eq!(
            std::fs::canonicalize(daemon.parent().unwrap()).unwrap(),
            install.join("bin")
        );
        probe.worker_program = install.join("bin").join(if cfg!(windows) {
            "mayhem-proxy-worker.exe"
        } else {
            "mayhem-proxy-worker"
        });
    }
    let rev = f.store().create(f.input.clone()).unwrap().revision;
    let rev = f.store().check(rev).unwrap().revision;
    let rev = f
        .store()
        .probe(rev, serde_json::from_value(json!(probe)).unwrap())
        .await
        .unwrap()
        .revision;
    let plan = f.store().publication_plan(rev, false).unwrap();
    let permit = peer.permit(&plan, "fiat").await;
    let rev = f
        .store()
        .publish(
            rev,
            &peer.rpc(),
            10000,
            plan.authorize(&publication::signer(123), Some(permit))
                .unwrap(),
        )
        .await
        .unwrap()
        .revision;
    let mut runtime = template(&f);
    runtime.bridge.url = bridge.config(false).url.to_string();
    private(&runtime.bridge.token_file, b"test-provider\n");
    let runtime_path = f.dir.path().join("runtime-template.json");
    private(&runtime_path, &serde_json::to_vec(&runtime).unwrap());
    let probe_path = f.dir.path().join("probe-plan.json");
    private(&probe_path, &serde_json::to_vec(&probe).unwrap());
    let mut flow = flow::config(&f);
    flow.probe_plan = Some(probe_path);
    flow.peer_rpc = Some(peer.rpc());
    let home = f.dir.path().join("home");
    private_directory(&home);
    let password = home.join("synthetic-password");
    private(&password, b"synthetic-fixture-password\n");
    flow.run = Some(mayhem_proxy::setup::RunSettings {
        template: runtime_path.clone(),
        wallet_password_file: Some(password),
    });
    let flow_path = f.dir.path().join("flow.json");
    private(&flow_path, &serde_json::to_vec(&flow).unwrap());
    let keypair = home.join("fixture-wallet.json");
    // Use the wallet library's actual encrypted storage format, with only a
    // deterministic disposable fixture key. The normal CLI wallet helper reads it.
    let assets = cli_assets::prepare(&binary, f.dir.path()).await;
    let wallet_script = r#"import fs from 'node:fs';import crypto from 'trac-crypto-api';const publicKey=process.argv[2];const data={publicKey,secretKey:'7b'.repeat(32)+publicKey,mnemonic:null,derivationPath:null};const e=crypto.data.encrypt(Buffer.from(JSON.stringify(data)),Buffer.from('synthetic-fixture-password'));fs.writeFileSync(process.argv[1],JSON.stringify({nonce:e.nonce.toString('hex'),salt:e.salt.toString('hex'),ciphertext:e.ciphertext.toString('hex')}),{mode:0o600});"#;
    let made = Command::new("node")
        .args(["--input-type=module", "-e", wallet_script])
        .arg(&keypair)
        .arg(f.input.provider_pubkey.as_str())
        .current_dir(assets.join("intercom"))
        .output()
        .await
        .unwrap();
    assert!(made.status.success(), "synthetic wallet creation failed");
    let bind = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = bind.local_addr().unwrap();
    drop(bind);
    let token = "ac".repeat(32);
    private(&home.join("mayhemd-control-token"), token.as_bytes());
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    async fn spawn_daemon(
        binary: &Path,
        home: &Path,
        address: std::net::SocketAddr,
        token: &str,
        client: &reqwest::Client,
        assets: &Path,
    ) -> tokio::process::Child {
        let mut command = Command::new(binary);
        cli_assets::configure(&mut command, assets, home);
        let child = command
            .arg("--home")
            .arg(home)
            .arg("--bind")
            .arg(address.to_string())
            .arg("--exit-after-ms")
            .arg("60000")
            .env("MAYHEMD_CONTROL_TOKEN", token)
            .stdout(Stdio::null())
            // This daemon and every child use only disposable fixture data.
            // Retain startup failures instead of reporting an opaque timeout.
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if client
                    .get(format!("http://{address}/status"))
                    .send()
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        child
    }
    async fn stop(child: &mut tokio::process::Child) {
        #[cfg(unix)]
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(child.id().unwrap() as i32).unwrap(),
            rustix::process::Signal::TERM,
        )
        .unwrap();
        // Windows uses the fixture daemon's bounded --exit-after-ms shutdown,
        // which exercises its normal child cleanup without killing foreign processes.
        let wait = if cfg!(windows) { 70 } else { 10 };
        assert!(
            tokio::time::timeout(Duration::from_secs(wait), child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
    async fn action(
        binary: &Path,
        home: &Path,
        keypair: &Path,
        flow: &Path,
        action: Value,
        assets: &Path,
    ) -> Value {
        let path = home.join("action.json");
        private(&path, &serde_json::to_vec(&action).unwrap());
        let mut command = Command::new(binary);
        cli_assets::configure(&mut command, assets, home);
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            command
                .args(["provider", "proxy", "setup", "wizard", "--config"])
                .arg(flow)
                .arg("--home")
                .arg(home)
                .arg("--keypair")
                .arg(keypair)
                .arg("--action-file")
                .arg(path)
                .env_remove("MAYHEM_WALLET_PASSWORD")
                .env_remove("MAYHEM_HOME")
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            output.status.success(),
            "wizard action {} failed: {}",
            action["action"],
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
    let mut process = spawn_daemon(&daemon, &home, address, &token, &client, &assets).await;
    let reviewed = action(
        &binary,
        &home,
        &keypair,
        &flow_path,
        json!({"action":"run_plan","expected_revision":rev}),
        &assets,
    )
    .await;
    let started=action(&binary,&home,&keypair,&flow_path,json!({"action":"start_run","expected_revision":rev,"plan_digest":reviewed["action_result"]["plan_digest"]}),&assets).await;
    assert_eq!(started["action_result"]["state"], "installed");
    let ready = tokio::time::timeout(Duration::from_secs(20), async {
        while backend.calls.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if ready.is_err() {
        let state = client
            .get(format!("http://{address}/status"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        panic!("synthetic controller did not probe: {state}");
    }
    let name = started["action_result"]["plan"]["launch"]["child_name"]
        .as_str()
        .unwrap();
    let status: Value = client
        .get(format!("http://{address}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["children"].as_object().unwrap().len(), 1);
    assert_eq!(status["children"][name]["running"], true);
    stop(&mut process).await;
    let original = f.store.join(format!(
        "wizard-managed-{}.json",
        started["action_result"]["plan"]["config_digest"]
            .as_str()
            .unwrap()
    ));
    let original_bytes = std::fs::read(&original).unwrap();
    // Manual-config diagnostics only disclose policy and public identifiers.
    // Use a private, detached copy. The installed controller stays pinned.
    let mut manual: Value = serde_json::from_slice(&original_bytes).unwrap();
    let manifest: Value =
        serde_json::from_str(include_str!("../../../../config/beta/mainnet.json")).unwrap();
    manual["network"]["network_id"] = json!(manifest["network"]["msb"]["network_id"].to_string());
    manual["network"]["msb_bootstrap"] = manifest["network"]["msb"]["bootstrap"].clone();
    manual["network"]["subnet_bootstrap"] = manifest["network"]["subnet"]["bootstrap"].clone();
    let path = home.join("manual.json");
    let bytes = serde_json::to_vec(&manual).unwrap();
    private(&path, &bytes);
    let mut inspect = Command::new(&binary);
    cli_assets::configure(&mut inspect, &assets, &home);
    inspect
        .args([
            "provider",
            "proxy",
            "setup",
            "settlement-policy",
            "--managed-config",
        ])
        .arg(&path);
    let result = inspect.output().await.unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["routes"][0]["matches"], false);
    assert_eq!(report["provider_pubkey"], manual["provider_pubkey"]);
    for hidden in [
        "config_file",
        "token_file",
        "peer_rpc_url",
        "worker_program",
        "bridge",
        "state_dir",
        "url",
    ] {
        assert!(!String::from_utf8_lossy(&result.stdout).contains(hidden));
    }
    assert!(!inspect
        .args(["--accept", d(90).as_str()])
        .output()
        .await
        .unwrap()
        .status
        .success());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    // Recovery needs the original retained config, not a new template or plan.
    std::fs::remove_file(&runtime_path).unwrap();
    let mut process = spawn_daemon(&daemon, &home, address, &token, &client, &assets).await;
    let recovered = action(
        &binary,
        &home,
        &keypair,
        &flow_path,
        json!({"action":"recover_run"}),
        &assets,
    )
    .await;
    assert_eq!(recovered["action_result"]["state"], "installed");
    assert_eq!(
        recovered["action_result"]["plan"],
        started["action_result"]["plan"]
    );
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(
        backend.calls.load(Ordering::SeqCst),
        2,
        "supervisor restart must not renew spent allowance"
    );
    let status: Value = client
        .get(format!("http://{address}/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["children"].as_object().unwrap().len(), 1);
    assert_eq!(status["children"][name]["running"], true);
    assert_eq!(std::fs::read(original).unwrap(), original_bytes);
    stop(&mut process).await;
    let budget = capacity::Authority::open_existing(
        f.dir.path().join("capacity.redb"),
        identity(&f),
        limits(),
    )
    .unwrap()
    .probe_budget(&d(2))
    .unwrap()
    .unwrap();
    assert_eq!(budget.used_attempts, 2);
    if let Some(path) = std::env::var_os("MAYHEM_SETUP_CLI_RUN_EVIDENCE") {
        std::fs::write(path,serde_json::to_vec_pretty(&json!({"schema_version":1,"fixture":"actual_cli_mayhemd_encrypted_synthetic_wallet_canonical_publication_and_worker_with_loopback_bridge_double","reviewed":reviewed["action_result"],"started":started["action_result"],"recovered":recovered["action_result"],"upstream_calls":2,"child_count":1,"budget":budget,"native_children_created":0})).unwrap()).unwrap();
    }

    // A replacement needs the initial template, unlike pure restart recovery.
    private(&runtime_path, &serde_json::to_vec(&runtime).unwrap());
    // Real stopped capacity store, then a targeted replacement through the
    // supervisor. Neither a preview nor accepting it may run a probe.
    let budget_command = |options: &[&str]| {
        let kind = options.first().unwrap().to_string();
        let mut command = Command::new(&binary);
        cli_assets::configure(&mut command, &assets, &home);
        command
            .args(["provider", "proxy", "setup", "probe-budget", "--config"])
            .arg(&flow_path)
            .arg("--home")
            .arg(&home)
            .arg("--keypair")
            .arg(&keypair)
            .arg("--wallet-password-file")
            .arg(home.join("synthetic-password"))
            .args(options)
            .env_remove("MAYHEM_WALLET_PASSWORD")
            .env_remove("MAYHEM_HOME");
        async move {
            let out = tokio::time::timeout(Duration::from_secs(30), command.output())
                .await
                .unwrap()
                .unwrap();
            assert!(
                out.status.success(),
                "budget command {:?} failed: {}",
                kind,
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        }
    };
    let usage: Value = serde_json::from_slice(&budget_command(&["--usage"]).await).unwrap();
    assert_eq!(usage["used_attempts"], 2);
    assert_eq!(usage["remaining_by_budget"], 0);
    assert_eq!(usage["outstanding_probe"], false);
    let mut process = spawn_daemon(&daemon, &home, address, &token, &client, &assets).await;
    let review: Value = serde_json::from_slice(
        &budget_command(&["--renew-every-seconds", "15", "--max-cost-microusd", "30"]).await,
    )
    .unwrap();
    let approve = review["acceptance_digest"].as_str().unwrap();
    assert_eq!(review["proposed"]["renew_every_seconds"], 15);
    assert_eq!(review["proposed"]["max_attempts"], 2);
    budget_command(&[
        "--renew-every-seconds",
        "15",
        "--max-cost-microusd",
        "30",
        "--accept",
        approve,
    ])
    .await;
    assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
    let next = f.store().inspect().unwrap().revision;
    let reviewed = action(
        &binary,
        &home,
        &keypair,
        &flow_path,
        json!({"action":"run_plan","expected_revision":next}),
        &assets,
    )
    .await;
    let resumed=action(&binary,&home,&keypair,&flow_path,json!({"action":"start_run","expected_revision":next,"plan_digest":reviewed["action_result"]["plan_digest"]}),&assets).await;
    assert_eq!(resumed["action_result"]["state"], "installed");
    tokio::time::timeout(Duration::from_secs(20), async {
        while backend.calls.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("fresh monitoring evidence after consent");
    // A real running supervisor owns the store. Read both CLIs and dashboard
    // state while it remains locked, without a key, probe, or new transaction.
    let diagnostic = |kind: &str| {
        let mut command = Command::new(&binary);
        cli_assets::configure(&mut command, &assets, &home);
        command
            .args(["provider", "proxy", kind, "--json", "--config"])
            .arg(&flow_path)
            .arg("--home")
            .arg(&home)
            .env_remove("MAYHEM_WALLET_PASSWORD")
            .env_remove("MAYHEM_HOME");
        async move {
            let out = command.output().await.unwrap();
            assert!(
                out.status.success(),
                "diagnostic failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(!String::from_utf8_lossy(&out.stdout).contains("synthetic-"));
            report
        }
    };
    let health = tokio::time::timeout(Duration::from_secs(14), async {
        loop {
            let report = diagnostic("health").await;
            if report["probe_budget"]["used_attempts"] == 3 {
                return report;
            }
            tokio::time::sleep(Duration::from_millis(650)).await;
        }
    })
    .await
    .expect("live report republished after renewal");
    assert_eq!(health["probe_budget"]["remaining_by_budget"], 0);
    assert_eq!(health["probe_budget"]["max_cost_microusd"], 30);
    assert_eq!(health["probe_budget"]["renew_every_seconds"], 15);
    assert_eq!(health["throughput_evidence"], "not_required");
    let diagnosis = diagnostic("doctor").await;
    assert_eq!(diagnosis["probe_budget"]["used_attempts"], 3);
    assert!(diagnosis["recommended_action"].is_string());
    let dashboard =
        mayhem_proxy::setup::Flow::open(mayhem_proxy::setup::FlowConfig::load(&flow_path).unwrap())
            .unwrap()
            .view()
            .unwrap();
    assert_eq!(
        dashboard
            .monitoring
            .unwrap()
            .probe_budget
            .unwrap()
            .used_attempts,
        3
    );

    // Remove only this disposable controller, leaving the supervisor available.
    let target = resumed["action_result"]["plan"]["launch"]["child_name"]
        .as_str()
        .unwrap();
    client
        .post(format!("http://{address}/children/remove"))
        .bearer_auth(&token)
        .json(&json!({"name":target}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let usage: Value = serde_json::from_slice(&budget_command(&["--usage"]).await).unwrap();
    assert_eq!(usage["used_attempts"], 3);
    assert_eq!(usage["allocated_cost_microusd"], 30);
    assert_eq!(usage["remaining_by_budget"], 0);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 3);
    let db = f.dir.path().join("capacity.redb");
    let archive = f.dir.path().join("previous.redb");
    std::fs::rename(&db, &archive).unwrap();
    let preserved = std::fs::read(&archive).unwrap();
    let inventory = home.join("fixture-inventory.json");
    private(
        &inventory,
        &serde_json::to_vec(&json!({"schema_version":1,
        "provider_pubkey":f.input.provider_pubkey, "market_id":f.input.membership.market_id,
        "membership_revision":f.input.membership.revision, "accepted_terms":[]}))
        .unwrap(),
    );
    peer.call(
        "rate-readiness",
        json!({"provider":f.input.provider_pubkey,"policy":f.input.settlement_policy}),
    )
    .await;
    let recover = |extra: &[&str]| {
        let mut command = Command::new(&binary);
        cli_assets::configure(&mut command, &assets, &home);
        command
            .args([
                "provider",
                "--verbose",
                "proxy",
                "setup",
                "recover-controller",
                "--config",
            ])
            .arg(&flow_path)
            .arg("--home")
            .arg(&home)
            .arg("--keypair")
            .arg(&keypair)
            .arg("--wallet-password-file")
            .arg(home.join("synthetic-password"))
            .arg("--inventory")
            .arg(&inventory)
            .args(extra)
            .env_remove("MAYHEM_WALLET_PASSWORD")
            .env_remove("MAYHEM_HOME");
        async move {
            tokio::time::timeout(Duration::from_secs(30), command.output())
                .await
                .unwrap()
                .unwrap()
        }
    };
    assert!(!recover(&[]).await.status.success());
    let preview = recover(&["--new-probes", "1"]).await;
    assert!(
        preview.status.success(),
        "recovery preview: {}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    let digest = report["acceptance_digest"].as_str().unwrap();
    assert_eq!(report["minimum_known_attempts"], 3);
    assert_eq!(report["proposed_budget"]["max_cost_microusd"], 40);
    assert!(!recover(&["--new-probes", "1", "--accept", digest])
        .await
        .status
        .success());
    let accepted = recover(&[
        "--new-probes",
        "1",
        "--accept",
        digest,
        "--confirm-retired",
        "--confirm-inventory",
    ])
    .await;
    assert!(
        accepted.status.success(),
        "recovery accept: {}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&accepted.stdout).unwrap(),
        report
    );
    assert_eq!(f.store().inspect().unwrap().probe_status, "not_run");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 3);
    assert!(!db.exists());
    assert_eq!(std::fs::read(&archive).unwrap(), preserved);
    stop(&mut process).await;
    peer.close().await;
}

#[test]
#[cfg_attr(
    windows,
    ignore = "requires isolated native Windows private NTFS fixture parent"
)]
fn platform_settlement_exact_network_and_policy() {
    let mut f = Fixture::new(ProxyEndpoint::Chat);
    let custom = f.input.network.clone();
    assert!(mayhem_proxy::setup::platform_policy(&custom)
        .unwrap()
        .is_none());
    f.input.network.network_id = "918".into();
    f.input.network.msb_bootstrap =
        "acbc3a4344d3a804101d40e53db1dda82b767646425af73599d4cd6577d69685".into();
    f.input.network.subnet_bootstrap =
        "2bd91db6dcc2bfc518ead2440739cbfca7055c095b2e7c2bf96349783a876e67".into();
    let policy = mayhem_proxy::setup::platform_policy(&f.input.network)
        .unwrap()
        .unwrap();
    assert_eq!(
        policy.digest().unwrap(),
        "d562deb003990ad3cb735744a2ba2897c7bf895d064ded5284c4a7603017068a"
    );
    for outcomes in 0..8 {
        for checkpoints in [false, true] {
            for expiry in [false, true] {
                let mut input = f.input.clone();
                let mut p = policy.clone();
                p.payable_outcomes.retain(|v| match v {
                    ProxyReceiptOutcome::Cancelled => outcomes & 1 != 0,
                    ProxyReceiptOutcome::Partial => outcomes & 2 != 0,
                    ProxyReceiptOutcome::Refused => outcomes & 4 != 0,
                    _ => true,
                });
                p.allow_checkpoints = checkpoints;
                if !expiry {
                    p.hold_expiry = None;
                }
                if p == policy {
                    continue;
                }
                input.settlement_policy = p;
                assert!(matches!(
                    f.store().create(input),
                    Err(Error::SettlementPolicy)
                ));
                assert!(!f.store.join("draft.json").exists());
            }
        }
    }
    f.input.settlement_policy = policy;
    let review = f.store().create(f.input.clone()).unwrap();
    assert_eq!(review.revision, 1);
    assert!(f
        .store()
        .settlement_review()
        .unwrap()
        .acceptance_digest
        .is_none());
}

#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "requires isolated native Windows private NTFS fixture parent"
)]
async fn settlement_repair_preserves_published_identity_budget_and_restarts_exact_run() {
    let mut f = publication::owned(ProxyEndpoint::Decisions, 142);
    let peer = publication::Peer::start(&mut f).await;
    let _backend = probes::backend(
        &mut f,
        200,
        serde_json::to_vec(&json!({"id":"u","answers":{"q":{"type":"noul","noul":0.7}}})).unwrap(),
        false,
        Duration::ZERO,
    );
    let probe = || {
        probes::plan(
            &f,
            json!({"model":"public-model","state":"synthetic","questions":{"q":{"type":"noul","instructions":"hello?"}}}),
        )
    };
    let host = Host::new();
    let store = f.store();
    store.create(f.input.clone()).unwrap();
    let checked = store.check(1).unwrap();
    let probed = store.probe(checked.revision, probe()).await.unwrap();
    let publication = store.publication_plan(probed.revision, false).unwrap();
    let permit = peer.permit(&publication, "fiat").await;
    let published = store
        .publish(
            probed.revision,
            &peer.rpc(),
            10000,
            publication
                .authorize(&publication::signer(142), Some(permit))
                .unwrap(),
        )
        .await
        .unwrap();
    let original = store
        .run_plan(
            published.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &host,
        )
        .unwrap();
    let installed = store
        .start_run(
            published.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &original.plan_digest,
            &host,
        )
        .await
        .unwrap();
    assert_eq!(installed.state, "installed");
    let draft = || std::fs::read(f.store.join("draft.json")).unwrap();
    let before = draft();
    let plan = store.settlement_review().unwrap();
    let digest = plan.acceptance_digest.unwrap();
    assert_eq!(
        plan.controller_to_retire,
        Some(original.launch.child_name.clone())
    );
    assert!(matches!(
        store
            .accept_platform_policy(&d(99), &peer.rpc(), 10000, Some(&host))
            .await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        store
            .accept_platform_policy(&digest, &peer.rpc(), 10000, Some(&host))
            .await,
        Err(Error::SettlementUnavailable)
    ));
    let _ = peer
        .call(
            "rate-readiness",
            json!({"provider":f.input.provider_pubkey,"policy":plan.platform_policy}),
        )
        .await;
    let counts = peer.call("status", json!({})).await;
    *host.mode.lock().unwrap() = "mismatch";
    assert!(matches!(
        store
            .accept_platform_policy(&digest, &peer.rpc(), 10000, Some(&host))
            .await,
        Err(Error::RunConflict)
    ));
    assert_eq!(draft(), before);
    assert!(host.retained.lock().unwrap().is_some());
    *host.mode.lock().unwrap() = "retire-ack-lost";
    assert!(matches!(
        store
            .accept_platform_policy(&digest, &peer.rpc(), 10000, Some(&host))
            .await,
        Err(Error::RunUnavailable)
    ));
    assert_eq!(draft(), before);
    assert!(host.retained.lock().unwrap().is_none());
    assert_eq!(
        store.inspect_run().unwrap().unwrap().plan.plan_digest,
        original.plan_digest
    );
    *host.mode.lock().unwrap() = "normal";
    let adopted = store
        .accept_platform_policy(&digest, &peer.rpc(), 10000, Some(&host))
        .await
        .unwrap();
    assert_eq!(adopted.current_hash, plan.platform_hash);
    assert!(adopted.acceptance_digest.is_none());
    assert!(store.inspect_run().unwrap().is_none());
    assert!(matches!(
        store
            .accept_platform_policy(&digest, &peer.rpc(), 10000, Some(&host))
            .await,
        Err(Error::Conflict)
    ));
    let after = store.inspect().unwrap();
    assert_eq!(after.offers, published.offers);
    assert_eq!(after.membership, published.membership);
    assert_eq!(after.probe_status, "protocol_validated");
    assert!(after.publication.unwrap().for_current_configuration);
    let prev: Value = serde_json::from_slice(&before).unwrap();
    let next: Value = serde_json::from_slice(&draft()).unwrap();
    assert_eq!(
        prev["publication"]["authorization"],
        next["publication"]["authorization"]
    );
    assert_eq!(
        prev["publication"]["evidence"],
        next["publication"]["evidence"]
    );
    assert!(store
        .start_run(
            after.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &original.plan_digest,
            &host
        )
        .await
        .is_err());
    let replacement = store
        .run_plan(after.revision, template(&f), probe(), &peer.rpc(), &host)
        .unwrap();
    assert_ne!(replacement.config_digest, original.config_digest);
    let new_run = store
        .start_run(
            after.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &replacement.plan_digest,
            &host,
        )
        .await
        .unwrap();
    assert_eq!(new_run.state, "installed");
    assert_eq!(host.installs.load(Ordering::SeqCst), 2);
    let config = |id: &Digest| {
        serde_json::from_slice::<Value>(
            &std::fs::read(f.store.join(format!("wizard-managed-{}.json", id.as_str()))).unwrap(),
        )
        .unwrap()
    };
    let mut expected = config(&original.config_digest);
    expected["routes"][0]["settlement_policy"] = json!(plan.platform_policy);
    assert_eq!(config(&replacement.config_digest), expected);
    assert_eq!(
        capacity::Authority::open_existing(
            f.dir.path().join("capacity.redb"),
            identity(&f),
            limits()
        )
        .unwrap()
        .probe_budget(&d(2))
        .unwrap()
        .unwrap()
        .used_attempts,
        1
    );
    assert_eq!(peer.call("status", json!({})).await, counts);
    peer.close().await;
}

#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "requires isolated native Windows private NTFS fixture parent"
)]
async fn renewal_is_bound_to_the_run_and_carries_usage_into_the_new_controller() {
    let mut f = publication::owned(ProxyEndpoint::Decisions, 143);
    let peer = publication::Peer::start(&mut f).await;
    let _backend = probes::backend(
        &mut f,
        200,
        serde_json::to_vec(&json!({"id":"u","answers":{"q":{"type":"noul","noul":0.7}}})).unwrap(),
        false,
        Duration::ZERO,
    );
    let probe = || {
        probes::plan(
            &f,
            json!({"model":"public-model","state":"synthetic","questions":{"q":{"type":"noul","instructions":"hello?"}}}),
        )
    };
    let host = Host::new();
    let store = f.store();
    store.create(f.input.clone()).unwrap();
    let checked = store.check(1).unwrap();
    let probed = store.probe(checked.revision, probe()).await.unwrap();
    let publication = store.publication_plan(probed.revision, false).unwrap();
    let permit = peer.permit(&publication, "fiat").await;
    let published = store
        .publish(
            probed.revision,
            &peer.rpc(),
            10000,
            publication
                .authorize(&publication::signer(143), Some(permit))
                .unwrap(),
        )
        .await
        .unwrap();
    let original = store
        .run_plan(
            published.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &host,
        )
        .unwrap();
    let installed = store
        .start_run(
            published.revision,
            template(&f),
            probe(),
            &peer.rpc(),
            &original.plan_digest,
            &host,
        )
        .await
        .unwrap();
    assert_eq!(installed.state, "installed");
    let draft = || std::fs::read(f.store.join("draft.json")).unwrap();
    let before = draft();

    let counts = peer.call("status", json!({})).await;
    let review = store.probe_budget_review(None, None).unwrap();
    assert!(review.acceptance_digest.is_none());
    assert_eq!(review.current.max_attempts, 2);
    for args in [(1, 50), (5, 20), (5, 19), (u64::MAX, 50)] {
        assert!(store
            .probe_budget_review(Some(args.0), Some(args.1))
            .is_err());
    }
    let digest = store
        .probe_budget_review(Some(5), Some(50))
        .unwrap()
        .acceptance_digest
        .unwrap();
    let rpc = peer.rpc();
    let accept = |attempts, plan| {
        store.accept_probe_budget(
            &digest,
            Some(attempts),
            Some(50),
            template(&f),
            plan,
            &rpc,
            &host,
        )
    };
    assert!(matches!(accept(4, probe()).await, Err(Error::Conflict)));
    let mut changed = probe();
    changed.timeout_ms += 1;
    assert!(accept(5, changed).await.is_err());
    *host.mode.lock().unwrap() = "mismatch";
    assert!(matches!(accept(5, probe()).await, Err(Error::RunConflict)));
    assert_eq!(draft(), before);
    assert!(host.retained.lock().unwrap().is_some());
    *host.mode.lock().unwrap() = "normal";
    accept(5, probe()).await.unwrap();
    assert!(accept(5, probe()).await.is_err());
    let store = f.store();
    let after = store.inspect().unwrap();
    assert_eq!(after.offers, published.offers);
    assert_eq!(after.membership, published.membership);
    assert!(after.publication.unwrap().for_current_configuration);
    let replacement = store
        .run_plan(after.revision, template(&f), probe(), &rpc, &host)
        .unwrap();
    assert_ne!(replacement.config_digest, original.config_digest);
    assert_eq!(replacement.probe_budget.max_attempts, 5);
    assert_eq!(replacement.probe_budget.max_cost_microusd, 50);
    let report = store
        .start_run(
            after.revision,
            template(&f),
            probe(),
            &rpc,
            &replacement.plan_digest,
            &host,
        )
        .await
        .unwrap();
    assert_eq!(report.state, "installed");
    let file = f.store.join(format!(
        "wizard-managed-{}.json",
        replacement.config_digest.as_str()
    ));
    let prepared =
        managed::Prepared::load_supervised_pinned(&file, &replacement.config_digest).unwrap();
    let signer =
        Arc::new(Authority::from_unlocked_wallet(publication::signer(143), identity(&f)).unwrap());
    drop(prepared.open(signer).unwrap());
    let retained = capacity::Authority::open_existing(
        f.dir.path().join("capacity.redb"),
        identity(&f),
        limits(),
    )
    .unwrap()
    .probe_budget(&d(2))
    .unwrap()
    .unwrap();
    assert_eq!(
        (retained.used_attempts, retained.allocated_cost_microusd),
        (1, 10)
    );
    assert_eq!(retained.policy, replacement.probe_budget);
    assert_eq!(peer.call("status", json!({})).await, counts);
    peer.close().await;
}

#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "requires isolated native Windows private NTFS fixture parent"
)]
async fn context_upgrade_replaces_only_the_joined_offer_and_recovers_between_writes() {
    Box::pin(upgrade_listing(false)).await
}

#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "requires isolated native Windows private NTFS fixture parent"
)]
async fn controller_recovery_preserves_64k_listing_and_retires_lost_run() {
    Box::pin(upgrade_listing(true)).await
}

async fn upgrade_listing(recover: bool) {
    use mayhem_proxy::setup::{Flow, FlowAction, RunSettings};
    let mut creator = publication::owned(ProxyEndpoint::Chat, 165);
    creator.input.membership.served_context = 8192;
    creator.input.offers[0].ctx_bracket = "ctx8192".into();
    let peer = publication::Peer::start(&mut creator).await;
    let original = creator.store();
    original.create(creator.input.clone()).unwrap();
    original.check(1).unwrap();
    let plan = original.publication_plan(2, false).unwrap();
    let permit = peer.permit(&plan, "fiat").await;
    original
        .publish(
            2,
            &peer.rpc(),
            10000,
            plan.authorize(&publication::signer(165), Some(permit))
                .unwrap(),
        )
        .await
        .unwrap();

    let mut f = publication::owned(ProxyEndpoint::Chat, 166);
    f.input.network = creator.input.network.clone();
    f.input.selection = Selection::JoinMarket;
    f.input.market = creator.input.market.clone();
    f.input.membership.market_id = creator.input.membership.market_id.clone();
    f.input.offers[0].market_id = f.input.membership.market_id.clone();
    f.input.membership.served_context = 8192;
    f.input.offers[0].ctx_bracket = "ctx8192".into();
    let sse = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"id":"u","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"},"finish_reason":null}]}),
        json!({"id":"u","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
    );
    let _backend = probes::backend(&mut f, 200, sse.into_bytes(), true, Duration::ZERO);
    let chat_template = || {
        let mut chat = template(&f);
        chat.tokenizer = bootstrap::choices(&f, ProxyEndpoint::Chat).tokenizer;
        chat
    };
    let probe = || {
        let mut p = probes::plan(
            &f,
            json!({"model":"public-model","messages":[{"role":"user","content":"synthetic"}],"max_tokens":16}),
        );
        p.streaming = true;
        p.request["stream"] = json!(true);
        p.budget.per_attempt_cost_microusd = 0;
        p.budget.max_cost_microusd = 0;
        p
    };
    let mut config = flow::config(&f);
    config.peer_rpc = Some(peer.rpc());
    config.timeout_ms = 10000;
    let probe_file = f.dir.path().join("probe.json");
    private(&probe_file, &serde_json::to_vec(&probe()).unwrap());
    config.probe_plan = Some(probe_file);
    let template_file = f.dir.path().join("template.json");
    private(
        &template_file,
        &serde_json::to_vec(&chat_template()).unwrap(),
    );
    config.run = Some(RunSettings {
        template: template_file,
        wallet_password_file: None,
    });
    let key = publication::signer(166);
    let host = Host::new();
    let store = f.store();
    store.create(f.input.clone()).unwrap();
    store.check(1).unwrap();
    let checked = store.probe(2, probe()).await.unwrap();
    let plan = store.publication_plan(checked.revision, false).unwrap();
    let permit = peer.permit(&plan, "fiat").await;
    // The original enrollment cannot accompany the update.
    private(&f.store.join("wizard-enrollment.json"), &serde_json::to_vec(&json!({"invoice":{"permit":{"body":permit.permit,"issuer_signature":permit.issuer_signature}}})).unwrap());
    let published = store
        .publish(
            checked.revision,
            &peer.rpc(),
            10000,
            plan.authorize(&key, Some(permit.clone())).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        published.publication_status,
        "canonical_operations_confirmed"
    );
    peer.call(
        "rate-readiness",
        json!({"provider":f.input.provider_pubkey,"policy":f.input.settlement_policy}),
    )
    .await;
    let before = store
        .run_plan(
            published.revision,
            chat_template(),
            probe(),
            &peer.rpc(),
            &host,
        )
        .unwrap();
    store
        .start_run(
            published.revision,
            chat_template(),
            probe(),
            &peer.rpc(),
            &before.plan_digest,
            &host,
        )
        .await
        .unwrap();
    // A prior explicit monitoring grant overrides the immutable probe file.
    let grant = store
        .probe_budget_review_with_renewal(Some(25000), None, Some(30))
        .unwrap();
    store
        .accept_probe_budget_with_renewal(
            &grant.acceptance_digest.unwrap(),
            Some(25000),
            None,
            Some(30),
            chat_template(),
            probe(),
            &peer.rpc(),
            &host,
        )
        .await
        .unwrap();
    let revision = store.inspect().unwrap().revision;
    let before = store
        .run_plan(revision, chat_template(), probe(), &peer.rpc(), &host)
        .unwrap();
    assert_eq!(before.probe_budget.max_attempts, 25000);
    assert_eq!(before.probe_budget.renew_every_seconds, Some(30));
    store
        .start_run(
            revision,
            chat_template(),
            probe(),
            &peer.rpc(),
            &before.plan_digest,
            &host,
        )
        .await
        .unwrap();
    let original_config = std::fs::read(f.store.join("draft.json")).unwrap();
    let counts = peer.call("status", json!({})).await;
    for tokens in [8192, 9000, 524288] {
        assert!(store
            .change_context(&config, tokens, None, None)
            .await
            .is_err());
    }
    let review = store
        .change_context(&config, 65536, None, None)
        .await
        .unwrap();
    assert_eq!(review.previous_context, 8192);
    assert_eq!(review.publication.as_ref().unwrap().operations.len(), 3);
    assert!(matches!(
        review.publication.as_ref().unwrap().operations[1].action,
        ProxyAction::UpdateMembership { .. }
    ));
    assert!(store
        .change_context(&config, 65536, Some(&d(177)), Some(&host))
        .await
        .is_err());
    assert_eq!(
        original_config,
        std::fs::read(f.store.join("draft.json")).unwrap()
    );
    assert!(host.retained.lock().unwrap().is_some());
    let digest = &review.acceptance_digest;
    *host.mode.lock().unwrap() = "mismatch";
    assert!(store
        .change_context(&config, 65536, Some(digest), Some(&host))
        .await
        .is_err());
    *host.mode.lock().unwrap() = "normal";
    store
        .change_context(&config, 65536, Some(digest), Some(&host))
        .await
        .unwrap();
    assert!(host.retained.lock().unwrap().is_none());
    assert!(store.inspect_run().unwrap().is_none());
    let cancel = store
        .change_context(&config, 8192, None, None)
        .await
        .unwrap();
    assert!(cancel.publication.is_none());
    store
        .change_context(&config, 8192, Some(&cancel.acceptance_digest), None)
        .await
        .unwrap();
    assert_eq!(store.inspect().unwrap().membership, f.input.membership);
    assert!(store
        .change_context(&config, 65536, Some(digest), None)
        .await
        .is_err());
    let again = store
        .change_context(&config, 65536, None, None)
        .await
        .unwrap();
    if let Some(binary) = std::env::var_os("MAYHEM_SETUP_CLI_BINARY") {
        // Exercise the named CLI both ways using an isolated, retired Run.
        let root = f.dir.path().join("proxy-setup");
        private_directory(&root);
        let bundle = root.join("context-test");
        private_directory(&bundle);
        private(
            &bundle.join("wizard.json"),
            &serde_json::to_vec(&config).unwrap(),
        );
        for accept in [false, true] {
            let mut command = tokio::process::Command::new(&binary);
            command
                .args([
                    "provider",
                    "proxy",
                    "setup",
                    "context",
                    "--name",
                    "context-test",
                    "--tokens",
                    "65536",
                    "--home",
                ])
                .arg(f.dir.path());
            if accept {
                command
                    .arg("--accept")
                    .arg(again.acceptance_digest.as_str());
            }
            let out = command.output().await.unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(printed, json!(again));
            assert_eq!(
                store.inspect().unwrap().context_update_from.is_some(),
                accept
            );
        }
    } else {
        store
            .change_context(&config, 65536, Some(&again.acceptance_digest), None)
            .await
            .unwrap();
    }
    let updated = store.inspect().unwrap();
    assert_eq!(updated.context_update_from, Some(8192));
    assert_eq!(updated.probe_status, "recheck_required");
    assert_eq!(updated.membership.served_context, 65536);
    assert_eq!(updated.membership.revision, 2);
    assert_eq!(updated.membership.market_id, f.input.membership.market_id);
    assert_eq!(updated.settlement_policy, f.input.settlement_policy);
    let mut expected = f.input.offers[0].clone();
    expected.membership_revision = 2;
    expected.ctx_bracket = "ctx65536".into();
    assert_eq!(updated.offers, vec![expected.clone()]);
    assert!(store.publication_plan(updated.revision, true).is_err());
    let plan = store.publication_plan(updated.revision, false).unwrap();
    assert_eq!(plan.plan_digest, review.publication.unwrap().plan_digest);
    assert!(plan.clone().authorize(&key, Some(permit)).is_err());
    assert!(store
        .publish(
            updated.revision,
            &peer.rpc(),
            10000,
            plan.clone().authorize(&key, None).unwrap()
        )
        .await
        .is_err());
    assert_eq!(
        counts["submissions"],
        peer.call("status", json!({})).await["submissions"]
    );
    let checked = store.probe(updated.revision, probe()).await.unwrap();
    assert_eq!(checked.probe_status, "protocol_validated");
    peer.call("mode", json!({"hide_after_submit":true})).await;
    let flow = Flow::open(config.clone()).unwrap();
    let result = flow
        .execute(
            FlowAction::Publish {
                expected_revision: checked.revision,
                offers_only: false,
                plan_digest: plan.plan_digest.clone(),
            },
            Some(&key),
        )
        .await
        .unwrap();
    let pending = result.view.review.unwrap();
    assert_eq!(pending.publication_status, "pending");
    assert!(store
        .change_context(&config, 8192, None, None)
        .await
        .is_err());
    peer.call("mode", json!({})).await;
    let done = f
        .store()
        .recover_publication(pending.revision, &peer.rpc(), 10000)
        .await
        .unwrap();
    assert_eq!(done.publication_status, "canonical_operations_confirmed");
    assert!(done.context_update_from.is_none());
    let after = peer
        .call("status", json!({"provider":f.input.provider_pubkey}))
        .await;
    assert_eq!(
        after["submissions"].as_u64().unwrap(),
        counts["submissions"].as_u64().unwrap() + 3
    );
    assert_eq!(after["permits"], counts["permits"]);
    assert_eq!(after["provider"]["active_memberships"], 1);
    assert_eq!(after["native_payout"], counts["native_payout"]);
    let replacement = store
        .run_plan(done.revision, chat_template(), probe(), &peer.rpc(), &host)
        .unwrap();
    assert_eq!(replacement.probe_budget, before.probe_budget);
    assert_ne!(replacement.config_digest, before.config_digest);
    let installed = store
        .start_run(
            done.revision,
            chat_template(),
            probe(),
            &peer.rpc(),
            &replacement.plan_digest,
            &host,
        )
        .await
        .unwrap();
    assert_eq!(installed.state, "installed");
    let file = f.store.join(format!(
        "wizard-managed-{}.json",
        replacement.config_digest.as_str()
    ));
    let prepared =
        managed::Prepared::load_supervised_pinned(&file, &replacement.config_digest).unwrap();
    let signer =
        Arc::new(Authority::from_unlocked_wallet(publication::signer(166), identity(&f)).unwrap());
    drop(prepared.open(signer).unwrap());
    let retained = capacity::Authority::open_existing(
        f.dir.path().join("capacity.redb"),
        identity(&f),
        limits(),
    )
    .unwrap()
    .probe_budget(&d(2))
    .unwrap()
    .unwrap();
    assert_eq!(retained.policy, before.probe_budget);
    assert_eq!(retained.used_attempts, 2);
    assert_eq!(retained.allocated_cost_microusd, 0);
    // Refresh a separate buyer's catalog from the actual published registry.
    // The creator's 8K offer stays available in the very same market.
    let client =
        mayhem_proxy::discovery::DiscoveryClient::new(&peer.rpc(), f.input.network.clone())
            .unwrap();
    let page = client
        .page(&mayhem_proxy::discovery::Query::catalog())
        .await
        .unwrap();
    assert!(!page.truncated);
    let catalog = mayhem_proxy::catalog::Catalog::open(
        f.dir.path().join("buyer.redb"),
        f.input.network.clone(),
    )
    .unwrap();
    catalog
        .apply(&catalog.refresh_ticket().unwrap(), &page, 10_000)
        .unwrap();
    let reader = catalog.read().unwrap();
    let all = reader
        .proxy_offers(&Default::default(), None, 100, 10_001)
        .unwrap();
    assert_eq!(all.entries.len(), 2);
    let query = |n| mayhem_proxy::directory::Query {
        minimum_context: Some(n),
        ..Default::default()
    };
    let upgraded = reader
        .proxy_offers(&query(65536), None, 100, 10_001)
        .unwrap();
    assert_eq!(upgraded.entries.len(), 1);
    assert!(upgraded.entries[0].catalog_eligible);
    assert_eq!(upgraded.entries[0].offer, expected);
    assert!(reader
        .proxy_offers(&query(65537), None, 100, 10_001)
        .unwrap()
        .entries
        .is_empty());
    if let Some(path) = std::env::var_os("MAYHEM_PROXY_CONTEXT_TEST_EVIDENCE") {
        write_evidence(Path::new(&path), &json!({"all":all,"upgraded":upgraded}));
    }
    let down = store
        .change_context(&config, 8192, None, None)
        .await
        .unwrap();
    let ProxyAction::SetOffer { offer: revisited } =
        &down.publication.unwrap().operations[2].action
    else {
        panic!()
    };
    assert_eq!(revisited.revision, 3);
    assert_eq!(revisited.membership_revision, 3);
    if recover {
        use mayhem_proxy::setup::ControllerInventory;
        let old_scope = f.dir.path();
        let db = old_scope.join("capacity.redb");
        let archive = old_scope.join("prior.redb");
        let journal = old_scope.join(format!("route-{}.redb", d(50).as_str()));
        let journal_before = std::fs::read(&journal).unwrap();
        let draft_before = std::fs::read(f.store.join("draft.json")).unwrap();
        let mut inventory = ControllerInventory {
            schema_version: 1,
            provider_pubkey: f.input.provider_pubkey.clone(),
            market_id: Digest::new(&f.input.membership.market_id).unwrap(),
            membership_revision: 2,
            accepted_terms: vec![],
        };
        *host.mode.lock().unwrap() = "stopped";
        // Never install over any file, even one that looks valid.
        assert!(store
            .recover_controller(&config, &inventory, 0, None, &key, &host)
            .await
            .is_err());
        std::fs::rename(&db, &archive).unwrap();
        let backup = std::fs::read(&archive).unwrap();
        assert!(store
            .run_plan(done.revision, chat_template(), probe(), &peer.rpc(), &host)
            .is_err());
        let monitoring = old_scope.join("monitoring.json");
        let sample = json!({"config":replacement.config_digest,"observed_ms":123456789,
            "routes":{(d(50).as_str()):{"running":true,"connected":true,
                "sent_slots":1,"free_slots":1,"reason":"fresh","needs_speed":true,
                "recovery_enabled":true,"recovering":false,
                "allowance":{"used_attempts":731,"max_attempts":25000,"remaining_by_budget":24269,
                    "renew_every_seconds":30,"allocated_cost_microusd":0,"max_cost_microusd":0,
                    "per_attempt_cost_microusd":0,"outstanding_probe":false}}}});
        private(&monitoring, &serde_json::to_vec(&sample).unwrap());
        for mode in ["normal", "offline", "mismatch"] {
            *host.mode.lock().unwrap() = mode;
            assert!(store
                .recover_controller(&config, &inventory, 0, None, &key, &host)
                .await
                .is_err());
        }
        *host.mode.lock().unwrap() = "stopped";
        assert!(store
            .recover_controller(
                &config,
                &inventory,
                0,
                None,
                &publication::signer(165),
                &host
            )
            .await
            .is_err());
        inventory.accepted_terms.push(d(42));
        assert!(
            matches!(store.recover_controller(&config,&inventory,0,None,&key,&host).await,Err(Error::Recovery(s)) if s.contains("reservation is open"))
        );
        inventory.accepted_terms.clear();
        let preview = store
            .recover_controller(&config, &inventory, 0, None, &key, &host)
            .await
            .unwrap();
        assert_eq!(preview.minimum_known_attempts, 731);
        assert_eq!(preview.withheld.attempts, 24269);
        assert_eq!(preview.proposed_budget, before.probe_budget);
        assert_eq!(preview.served_context, 65536);
        assert!(preview.journal_generation.is_some());
        assert_eq!(preview.publication.operations.len(), 3);
        assert!(matches!(
            preview.publication.operations[1].action,
            ProxyAction::UpdateMembership { .. }
        ));
        assert!(store
            .recover_controller(
                &config,
                &inventory,
                1,
                Some(&preview.acceptance_digest),
                &key,
                &host
            )
            .await
            .is_err());
        assert_eq!(
            std::fs::read(f.store.join("draft.json")).unwrap(),
            draft_before
        );
        assert!(!db.exists());
        let review = store
            .recover_controller(&config, &inventory, 1, None, &key, &host)
            .await
            .unwrap();
        let digest = &review.acceptance_digest;
        *host.mode.lock().unwrap() = "retire-ack-lost";
        // A running process is never retired by the recovery command.
        assert!(store
            .recover_controller(&config, &inventory, 1, Some(digest), &key, &host)
            .await
            .is_err());
        assert!(host.retained.lock().unwrap().is_some());
        *host.mode.lock().unwrap() = "stopped-ack-lost";
        assert!(matches!(
            store
                .recover_controller(&config, &inventory, 1, Some(digest), &key, &host)
                .await,
            Err(Error::RunUnavailable)
        ));
        assert!(host.retained.lock().unwrap().is_none());
        assert_eq!(
            std::fs::read(f.store.join("draft.json")).unwrap(),
            draft_before
        );
        assert!(!db.exists());
        *host.mode.lock().unwrap() = "stopped";
        store
            .recover_controller(&config, &inventory, 1, Some(digest), &key, &host)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(
                f.store
                    .join(format!("wizard-before-recovery-{}.json", digest.as_str()))
            )
            .unwrap(),
            draft_before
        );
        assert!(host.retained.lock().unwrap().is_none());
        assert!(store
            .recover_controller(&config, &inventory, 1, Some(digest), &key, &host)
            .await
            .is_err());
        let fresh = store.inspect().unwrap();
        assert_eq!(fresh.probe_status, "not_run");
        assert_eq!(fresh.membership.revision, 3);
        assert_eq!(fresh.membership.served_context, 65536);
        assert_eq!(
            fresh.offers[0].slot_id().unwrap(),
            expected.slot_id().unwrap()
        );
        assert_eq!(fresh.offers[0].rates, expected.rates);
        assert_eq!(fresh.settlement_policy, updated.settlement_policy);
        assert!(store
            .change_context(&config, 65536, None, None)
            .await
            .is_err());
        let plan = store.publication_plan(fresh.revision, false).unwrap();
        assert_eq!(plan.plan_digest, review.publication.plan_digest);
        assert!(store
            .publish(
                fresh.revision,
                &peer.rpc(),
                10000,
                plan.clone().authorize(&key, None).unwrap()
            )
            .await
            .is_err());
        assert_eq!(
            after["submissions"],
            peer.call("status", json!({})).await["submissions"]
        );
        let checked = store.probe(fresh.revision, probe()).await.unwrap();
        assert_eq!(checked.probe_status, "protocol_validated");
        let republished = store
            .publish(
                checked.revision,
                &peer.rpc(),
                10000,
                plan.authorize(&key, None).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            republished.publication_status,
            "canonical_operations_confirmed"
        );
        let current = store
            .run_plan(
                republished.revision,
                chat_template(),
                probe(),
                &peer.rpc(),
                &host,
            )
            .unwrap();
        assert_eq!(current.probe_budget.max_attempts, 25001);
        *host.mode.lock().unwrap() = "normal";
        let started = store
            .start_run(
                republished.revision,
                chat_template(),
                probe(),
                &peer.rpc(),
                &current.plan_digest,
                &host,
            )
            .await
            .unwrap();
        assert_eq!(started.state, "installed");
        let file = f.store.join(format!(
            "wizard-managed-{}.json",
            current.config_digest.as_str()
        ));
        let loaded =
            managed::Prepared::load_supervised_pinned(&file, &current.config_digest).unwrap();
        drop(
            loaded
                .open(Arc::new(
                    Authority::from_unlocked_wallet(publication::signer(166), identity(&f))
                        .unwrap(),
                ))
                .unwrap(),
        );
        let path: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let cap = capacity::Authority::open_existing(
            Path::new(path["state_dir"].as_str().unwrap()).join("capacity.redb"),
            identity(&f),
            limits(),
        )
        .unwrap();
        let used = cap.probe_budget(&d(2)).unwrap().unwrap();
        assert_eq!(used.used_attempts, 732);
        assert_eq!(used.recovery_hold.as_ref().unwrap().attempts, 24269);
        assert_eq!(used.remaining_at(1), 0);
        let final_state = peer
            .call("status", json!({"provider":f.input.provider_pubkey}))
            .await;
        assert_eq!(final_state["permits"], counts["permits"]);
        assert_eq!(final_state["native_payout"], counts["native_payout"]);
        assert_eq!(final_state["provider"]["active_memberships"], 1);
        assert_eq!(std::fs::read(&archive).unwrap(), backup);
        assert_eq!(std::fs::read(&journal).unwrap(), journal_before);
        assert!(!db.exists());
    }
    peer.close().await;
}
