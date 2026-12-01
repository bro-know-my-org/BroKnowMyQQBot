use super::*;
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use bot_core::{Action, ActionResult, Adapter, AdapterError, AdapterId, EventSender};
use plugin_api::{
    HandlerOutput, HostQueries, PluginError, PluginEventEnvelope, PluginManifest, StaticPlugin,
};
use plugin_host::{PluginStore, StaticPluginHost};
use std::{
    collections::BTreeSet,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tower::ServiceExt as _;

const MANIFEST: &str = r#"
manifest_version = 1
id = "dev.bkm.webhook-fixture"
version = "0.1.0"
protocol = ">=1.8,<2.0"
name = "Webhook receiver"
[[subscriptions]]
id = "hook"
event = "webhook.received"
[[webhooks]]
id = "incoming"
method = "POST"
content_type = "application/json"
"#;
const TOKEN: &str = "fake-token-for-the-webhook-fixture";
const ENTRY: &str = "deploy";
const INSTANCE: &str = "dev.bkm.webhook-fixture/default";
const ADAPTER: &str = "test-adapter";

#[test]
fn manifest_requires_a_matching_subscription_and_protocol() {
    assert_eq!(
        PluginManifest::from_toml(MANIFEST).unwrap().webhooks[0].id,
        "incoming"
    );
    for manifest in [
        MANIFEST.replace(">=1.8", ">=1.7"),
        MANIFEST.replace("webhook.received", "message.created"),
        MANIFEST.replace("POST", "GET"),
        format!(
            "{MANIFEST}{}",
            &MANIFEST[MANIFEST.find("[[webhooks]]").unwrap()..]
        ),
    ] {
        assert!(PluginManifest::from_toml(&manifest).is_err(), "{manifest}");
    }
    let mut flags = Config::default();
    assert!(!flags.enabled());
    flags.listen = "0.0.0.0:52744".parse().unwrap();
    assert!(flags.validate().is_err());
}

struct Receiver {
    manifest: PluginManifest,
    received: Mutex<Vec<PluginEventEnvelope>>,
    fail_next: AtomicBool,
    pause: Mutex<Option<Arc<tokio::sync::Notify>>>,
    send_pair: bool,
}

fn receiver() -> Arc<Receiver> {
    Arc::new(Receiver {
        manifest: PluginManifest::from_toml(MANIFEST).unwrap(),
        received: Mutex::default(),
        fail_next: AtomicBool::new(false),
        pause: Mutex::default(),
        send_pair: false,
    })
}

fn host_with_adapter(store: PluginStore) -> StaticPluginHost {
    StaticPluginHost::new(store).with_adapter(Arc::new(MockAdapter(AdapterId::new(ADAPTER))))
}

#[async_trait]
impl StaticPlugin for Receiver {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    async fn on_event(
        &self,
        event: &PluginEventEnvelope,
        _: &dyn HostQueries,
    ) -> Result<HandlerOutput, PluginError> {
        self.received.lock().unwrap().push(event.clone());
        let resume = self.pause.lock().unwrap().take();
        if let Some(resume) = resume {
            resume.notified().await;
        }
        if self.fail_next.swap(false, Ordering::Relaxed) {
            return Err(PluginError::Permanent("test receiver failure".to_owned()));
        }
        let mut output = HandlerOutput::default();
        if self.send_pair && event.event_type == plugin_api::WEBHOOK_RECEIVED {
            for id in ["first", "second"] {
                output.commands.push(plugin_api::PluginCommand {
                    command_id: id.to_owned(),
                    kind: "message.send".to_owned(),
                    idempotency_key: None,
                    deadline_ms: None,
                    payload: json!({"target":{"scope":"private","user_id":"test"},"content":id}),
                });
            }
        }
        Ok(output)
    }
}

struct MockAdapter(AdapterId);

#[async_trait]
impl Adapter for MockAdapter {
    fn id(&self) -> &AdapterId {
        &self.0
    }
    fn platform(&self) -> &'static str {
        "mock"
    }
    async fn run(&self, _: EventSender, _: ShutdownSignal) -> Result<(), AdapterError> {
        Ok(())
    }
    async fn execute(&self, _: Action) -> Result<ActionResult, AdapterError> {
        Ok(ActionResult {
            message_id: None,
            raw: json!({}),
        })
    }
}

async fn post(router: &Router, token: &str, body: &'static str) -> (StatusCode, HeaderMap, Body) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/hooks/deploy")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header("Idempotency-Key", "release-42")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let (parts, body) = response.into_parts();
    (status, parts.headers, body)
}

#[tokio::test]
async fn binding_admits_once_and_stops_when_its_instance_is_disabled() {
    let store = PluginStore::in_memory().unwrap();
    let plugin = receiver();
    let other = receiver();
    let mut host = host_with_adapter(store.clone());
    host.register(plugin.clone(), INSTANCE, BTreeMap::new(), BTreeSet::new())
        .await
        .unwrap();
    host.register(
        other.clone(),
        "dev.bkm.webhook-fixture/other",
        BTreeMap::new(),
        BTreeSet::new(),
    )
    .await
    .unwrap();
    let manager = PluginManager::new(host.clone(), store, BTreeMap::new(), BTreeSet::new());
    let binding = Binding {
        enabled: true,
        instance_id: INSTANCE.to_owned(),
        hook_id: "incoming".to_owned(),
        adapter_id: ADAPTER.to_owned(),
        token_env: "BKMQB_WEBHOOK_TOKEN_TEST".to_owned(),
    };
    let (router, jobs) = router(BTreeMap::from([(
        ENTRY.to_owned(),
        Route {
            binding,
            token: Sha256::digest(TOKEN.as_bytes()).into(),
        },
    )]));
    let (_shutdown, signal) = bot_core::shutdown_channel();
    let worker = tokio::spawn(run_jobs(manager, jobs, signal));
    let (status, headers, _) = post(&router, "bad", "{}").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(headers[header::WWW_AUTHENTICATE], "Bearer");
    let (status, _, body) = post(&router, TOKEN, r#"{"text":"first"}"#).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let receipt = to_bytes(body, 1024).await.unwrap();
    let (status, _, body) = post(&router, TOKEN, r#"{"text":"changed"}"#).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(receipt, to_bytes(body, 1024).await.unwrap());
    drop(router);
    worker.await.unwrap();
    {
        let seen = plugin.received.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].payload,
            json!({"hook_id":"incoming","entry":"deploy","body":{"text":"first"}})
        );
        assert_eq!(seen[0].adapter_id, ADAPTER);
        assert_eq!(seen[0].event_type, "webhook.received");
    }
    assert!(other.received.lock().unwrap().is_empty());
    host.set_instance_enabled(INSTANCE, false).await.unwrap();
    assert!(matches!(
        Arc::new(host)
            .enqueue_webhook(INSTANCE, "incoming", ADAPTER, ENTRY, "next", &json!({}))
            .await,
        Err(PluginHostError::WebhookUnavailable)
    ));
}

#[tokio::test]
async fn webhook_recovery_accepts_safe_depth_and_rejects_bodies_with_no_wrapper_headroom() {
    let store = PluginStore::in_memory().unwrap();
    let mut initial = host_with_adapter(store.clone());
    initial
        .register(receiver(), INSTANCE, BTreeMap::new(), BTreeSet::new())
        .await
        .unwrap();
    let initial = Arc::new(initial);
    let nested = |depth: usize| (0..depth).fold(json!("leaf"), |value, _| json!([value]));
    let too_deep = nested(127);
    assert!(serde_json::from_slice::<Value>(&serde_json::to_vec(&too_deep).unwrap()).is_ok());
    assert!(matches!(
        initial
            .enqueue_webhook(
                INSTANCE,
                "incoming",
                ADAPTER,
                ENTRY,
                "inadmissible",
                &too_deep
            )
            .await,
        Err(PluginHostError::WebhookBodyTooDeep)
    ));
    let accepted = nested(120);
    {
        let job = initial
            .enqueue_webhook(INSTANCE, "incoming", ADAPTER, ENTRY, "recover", &accepted)
            .await
            .unwrap();
        assert!(job.is_some());
    }
    drop(initial);
    let mut restarted = host_with_adapter(store);
    let recovered = receiver();
    restarted
        .register(
            recovered.clone(),
            INSTANCE,
            BTreeMap::new(),
            BTreeSet::new(),
        )
        .await
        .unwrap();
    let seen = recovered.received.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].payload["body"], accepted);
}

#[tokio::test]
async fn two_upgrades_dispatch_queued_webhook_to_current_receiver_once() {
    let mut host = Arc::new(host_with_adapter(PluginStore::in_memory().unwrap()));
    let previous = receiver();
    Arc::make_mut(&mut host)
        .register(previous.clone(), INSTANCE, BTreeMap::new(), BTreeSet::new())
        .await
        .unwrap();
    let mut first = host
        .enqueue_webhook(
            INSTANCE,
            "incoming",
            ADAPTER,
            ENTRY,
            "upgrade",
            &json!({"text":"original"}),
        )
        .await
        .unwrap()
        .unwrap();
    // An idempotent retry can wake a pending event, using its original body.
    let mut retry = host
        .enqueue_webhook(
            INSTANCE,
            "incoming",
            ADAPTER,
            ENTRY,
            "upgrade",
            &json!({"text":"replacement"}),
        )
        .await
        .unwrap()
        .unwrap();
    let mut intermediate = receiver();
    let manifest = &mut Arc::get_mut(&mut intermediate).unwrap().manifest;
    manifest.webhooks.clear();
    manifest.subscriptions.clear();
    Arc::make_mut(&mut host)
        .upgrade(
            INSTANCE,
            intermediate.clone(),
            BTreeMap::new(),
            BTreeSet::new(),
        )
        .await
        .unwrap();
    let replacement = receiver();
    Arc::make_mut(&mut host)
        .upgrade(
            INSTANCE,
            replacement.clone(),
            BTreeMap::new(),
            BTreeSet::new(),
        )
        .await
        .unwrap();
    first.deliver(|| Ok(Arc::clone(&host))).await.unwrap();
    retry.deliver(|| Ok(Arc::clone(&host))).await.unwrap();
    assert!(previous.received.lock().unwrap().is_empty());
    assert!(intermediate.received.lock().unwrap().is_empty());
    let deliveries = replacement.received.lock().unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].payload["body"], json!({"text":"original"}));
}

#[tokio::test]
async fn store_failure_after_claim_retries_only_uncommitted_invocations() {
    let fixture = crate::plugin_configuration::fixture::Fixture::new(false);
    let path = fixture.directory.join("plugins.db");
    let mut host = host_with_adapter(fixture.store.clone());
    let plugin = receiver();
    host.register(plugin.clone(), INSTANCE, BTreeMap::new(), BTreeSet::new())
        .await
        .unwrap();
    let host = Arc::new(host);
    let database = rusqlite::Connection::open(path).unwrap();
    for (claimed_status, final_status, invocations) in
        [("running", "dead_letter", 2), ("committed", "succeeded", 1)]
    {
        plugin.received.lock().unwrap().clear();
        plugin
            .fail_next
            .store(claimed_status == "running", Ordering::Relaxed);
        let mut job = host
            .enqueue_webhook(
                INSTANCE,
                "incoming",
                ADAPTER,
                ENTRY,
                claimed_status,
                &json!({"test": true}),
            )
            .await
            .unwrap()
            .unwrap();
        database
            .execute_batch(&format!(
                "CREATE TRIGGER fail_status BEFORE UPDATE OF status ON plugin_deliveries
             WHEN OLD.status = '{claimed_status}' AND NEW.status = '{final_status}'
             BEGIN SELECT RAISE(ABORT, 'test write failure'); END;"
            ))
            .unwrap();
        assert!(matches!(
            job.deliver(|| Ok(Arc::clone(&host))).await,
            Err(PluginHostError::Store(_))
        ));
        if claimed_status == "running" {
            database
                .execute_batch(
                    "CREATE TRIGGER fail_cleanup BEFORE UPDATE OF status ON plugin_deliveries
                 WHEN OLD.status = 'running' AND NEW.status = 'pending'
                 BEGIN SELECT RAISE(ABORT, 'test cleanup failure'); END;",
                )
                .unwrap();
            assert!(matches!(job.defer(&host), Err(PluginHostError::Store(_))));
            drop(job);
            database.execute_batch("DROP TRIGGER fail_cleanup").unwrap();
            job = host
                .enqueue_webhook(
                    INSTANCE,
                    "incoming",
                    ADAPTER,
                    ENTRY,
                    claimed_status,
                    &json!({"changed": true}),
                )
                .await
                .unwrap()
                .unwrap();
        }
        database.execute_batch("DROP TRIGGER fail_status").unwrap();
        job.deliver(|| Ok(Arc::clone(&host))).await.unwrap();
        assert_eq!(plugin.received.lock().unwrap().len(), invocations);
        assert_eq!(
            plugin.received.lock().unwrap().last().unwrap().payload["body"],
            json!({"test": true})
        );
        let result: String = database
            .query_row(
                "SELECT status FROM plugin_deliveries WHERE instance_id = ? AND event_id = ?",
                [INSTANCE, claimed_status],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(result, "succeeded");
    }
}

#[tokio::test]
async fn webhook_dispatch_keeps_reconciling_until_the_store_recovers() {
    let fixture = crate::plugin_configuration::fixture::Fixture::new(false);
    let database = rusqlite::Connection::open(fixture.directory.join("plugins.db")).unwrap();
    let mut host = host_with_adapter(fixture.store.clone());
    let plugin = receiver();
    host.register(plugin.clone(), INSTANCE, BTreeMap::new(), BTreeSet::new())
        .await
        .unwrap();
    let manager = PluginManager::new(
        host.clone(),
        fixture.store.clone(),
        BTreeMap::new(),
        BTreeSet::new(),
    );
    let job = host
        .enqueue_webhook(INSTANCE, "incoming", ADAPTER, ENTRY, "fault", &json!({}))
        .await
        .unwrap()
        .unwrap();
    let resume = Arc::new(tokio::sync::Notify::new());
    *plugin.pause.lock().unwrap() = Some(Arc::clone(&resume));
    database.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let (_stop, signal) = bot_core::shutdown_channel();
    let task = tokio::spawn(dispatch(manager, job, signal));
    tokio::task::yield_now().await;
    let started = std::time::Instant::now();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(40),
            host.enqueue_webhook(
                INSTANCE,
                "incoming",
                ADAPTER,
                ENTRY,
                "store-blocked",
                &json!({})
            ),
        )
        .await
        .is_err()
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    database.execute_batch("ROLLBACK").unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while plugin.received.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    database.execute_batch("BEGIN EXCLUSIVE").unwrap();
    resume.notify_one();
    let busy_ms: u64 = database
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(busy_ms + 250)).await;
    assert!(!task.is_finished());
    database.execute_batch("ROLLBACK").unwrap();
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plugin.received.lock().unwrap().len(), 2);
    let status: String = database
        .query_row(
            "SELECT status FROM plugin_deliveries WHERE event_id = 'fault'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "succeeded");
}

#[tokio::test]
async fn permanent_store_failure_releases_the_delivery_slot() {
    let fixture = crate::plugin_configuration::fixture::Fixture::new(false);
    let database = rusqlite::Connection::open(fixture.directory.join("plugins.db")).unwrap();
    let mut host = host_with_adapter(fixture.store.clone());
    let plugin = receiver();
    host.register(plugin.clone(), INSTANCE, BTreeMap::new(), BTreeSet::new())
        .await
        .unwrap();
    let manager = PluginManager::new(
        host.clone(),
        fixture.store.clone(),
        BTreeMap::new(),
        BTreeSet::new(),
    );
    let job = host
        .enqueue_webhook(
            INSTANCE,
            "incoming",
            ADAPTER,
            ENTRY,
            "permanent",
            &json!({}),
        )
        .await
        .unwrap()
        .unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER fail_one_delivery BEFORE UPDATE OF status ON plugin_deliveries
         WHEN OLD.event_id = 'permanent' AND NEW.status = 'dead_letter'
         BEGIN SELECT RAISE(ABORT, 'localized failure'); END;",
        )
        .unwrap();
    plugin.fail_next.store(true, Ordering::Relaxed);
    let (_stop, signal) = bot_core::shutdown_channel();
    tokio::time::timeout(
        Duration::from_secs(1),
        dispatch(manager.clone(), job, signal.clone()),
    )
    .await
    .unwrap();
    let pending: String = database
        .query_row(
            "SELECT status FROM plugin_deliveries WHERE event_id = 'permanent'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending, "pending");
    let healthy = host
        .enqueue_webhook(
            INSTANCE,
            "incoming",
            ADAPTER,
            "another-binding",
            "healthy",
            &json!({}),
        )
        .await
        .unwrap()
        .unwrap();
    dispatch(manager, healthy, signal).await;
    assert_eq!(
        plugin.received.lock().unwrap().last().unwrap().event_id,
        "healthy"
    );
}

#[tokio::test]
async fn recovering_a_committed_completion_keeps_remaining_siblings() {
    let fixture = crate::plugin_configuration::fixture::Fixture::new(false);
    let database = rusqlite::Connection::open(fixture.directory.join("plugins.db")).unwrap();
    let mut plugin = receiver();
    let receiver = Arc::get_mut(&mut plugin).unwrap();
    receiver.send_pair = true;
    receiver
        .manifest
        .permissions
        .actions
        .insert("message.send".to_owned());
    receiver
        .manifest
        .subscriptions
        .push(plugin_api::Subscription {
            id: "action-results".to_owned(),
            event: "action.completed".to_owned(),
            priority: 0,
            scopes: BTreeSet::new(),
        });
    let mut host = host_with_adapter(fixture.store.clone());
    host.register(
        plugin.clone(),
        INSTANCE,
        BTreeMap::new(),
        BTreeSet::from(["message.send".to_owned()]),
    )
    .await
    .unwrap();
    let host = Arc::new(host);
    let mut job = host
        .enqueue_webhook(
            INSTANCE,
            "incoming",
            ADAPTER,
            ENTRY,
            "completion-test",
            &json!({}),
        )
        .await
        .unwrap()
        .unwrap();
    database
        .execute_batch(
            "CREATE TRIGGER fail_completion BEFORE UPDATE OF status ON plugin_deliveries
         WHEN OLD.event_id LIKE 'action/%' AND OLD.status = 'committed' AND NEW.status = 'succeeded'
         BEGIN SELECT RAISE(ABORT, 'test write failure'); END;",
        )
        .unwrap();
    assert!(matches!(
        job.deliver(|| Ok(Arc::clone(&host))).await,
        Err(PluginHostError::Store(_))
    ));
    database
        .execute_batch("DROP TRIGGER fail_completion")
        .unwrap();
    job.deliver(|| Ok(Arc::clone(&host))).await.unwrap();
    let statuses: (u32, u32) = database
        .query_row(
            "SELECT (SELECT COUNT(*) FROM command_ledger),
                (SELECT COUNT(*) FROM plugin_deliveries WHERE status = 'succeeded')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(statuses, (2, 3));
    let seen = plugin.received.lock().unwrap();
    assert_eq!(
        seen.iter()
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>(),
        [
            plugin_api::WEBHOOK_RECEIVED,
            "action.completed",
            "action.completed"
        ]
    );
}

#[tokio::test]
async fn deferring_a_duplicate_preserves_the_live_delivery_claim() {
    let fixture = crate::plugin_configuration::fixture::Fixture::new(false);
    let database = rusqlite::Connection::open(fixture.directory.join("plugins.db")).unwrap();
    let plugin = receiver();
    let resume = Arc::new(tokio::sync::Notify::new());
    *plugin.pause.lock().unwrap() = Some(Arc::clone(&resume));
    let mut host = host_with_adapter(fixture.store.clone());
    host.register(plugin.clone(), INSTANCE, BTreeMap::new(), BTreeSet::new())
        .await
        .unwrap();
    let host = Arc::new(host);
    let mut original = host
        .enqueue_webhook(INSTANCE, "incoming", ADAPTER, ENTRY, "live", &json!({}))
        .await
        .unwrap()
        .unwrap();
    let active_host = Arc::clone(&host);
    let running =
        tokio::spawn(async move { original.deliver(|| Ok(Arc::clone(&active_host))).await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while plugin.received.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let detected = host
        .enqueue_webhook(INSTANCE, "incoming", ADAPTER, ENTRY, "live", &json!({}))
        .await
        .unwrap()
        .unwrap();
    detected.defer(&host).unwrap();
    let status = || {
        database
            .query_row(
                "SELECT status FROM plugin_deliveries WHERE event_id = 'live'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    assert_eq!(status(), "running");
    resume.notify_one();
    running.await.unwrap().unwrap();
    assert_eq!(status(), "succeeded");
    assert_eq!(plugin.received.lock().unwrap().len(), 1);
}
