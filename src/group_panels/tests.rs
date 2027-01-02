use super::{
    journal::Journal,
    plan::{Change, Inventory, plan},
    sync::{Failure, reconcile},
    *,
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
};
use qqbot_protocol::{OpenApiClient, TokenManager};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

fn item(name: &str) -> PanelItem {
    PanelItem {
        name: name.into(),
        desc: "description".into(),
        item_type: PanelItemType::Command,
        only_admin: false,
        link: None,
    }
}

fn groups(n: usize) -> Desired {
    (0..n)
        .map(|i| (format!("g{i:04}"), vec![item("ping")]))
        .collect()
}

#[test]
fn explicit_authorization_and_order() {
    let mut qq:crate::config::QqConfig=toml::from_str(r#"
        [[group_panels]]
        adapter_id="qq-official-main"
        group_openids=["a","b"]
        commands=[{plugin_id="p",instance_id="p/a",name="first"},{plugin_id="q",instance_id="q/b",name="second"}]
    "#).unwrap();
    validate(&qq).unwrap();
    let catalog = vec![
        (
            "q".into(),
            "q/b".into(),
            serde_json::from_value(
                json!({"name":"second","qq_group_panel":{"description":"two","only_admin":true}}),
            )
            .unwrap(),
        ),
        (
            "p".into(),
            "p/a".into(),
            serde_json::from_value(json!({"name":"first","description":"one","qq_group_panel":{}}))
                .unwrap(),
        ),
    ];
    let desired_items = desired(&qq.group_panels, "/", &catalog);
    assert_eq!(desired_items["a"], desired_items["b"]);
    assert_eq!(desired_items["a"][0].desc, "one");
    assert!(desired_items["a"][1].only_admin);
    assert!(desired(&qq.group_panels, "!", &catalog).is_empty());
    assert!(desired(&[], "/", &catalog).is_empty());
    qq.group_panels[0].commands.reverse();
    let reversed = desired(&qq.group_panels, "/", &catalog);
    assert_eq!(
        reversed["a"],
        [desired_items["a"][1].clone(), desired_items["a"][0].clone()]
    );
    qq.group_panels[0].commands.reverse();
    let original = qq.group_panels[0].clone();
    qq.group_panels[0].commands[0].instance_id = "other".into();
    let remaining = desired(&qq.group_panels, "/", &catalog);
    assert_eq!(remaining["a"].len(), 1);
    assert_eq!(remaining["a"][0].name, "second");
    qq.group_panels[0] = original.clone();
    qq.group_panels.push(original.clone());
    assert!(validate(&qq).is_err());
    qq.group_panels.pop();
    qq.group_panels[0]
        .commands
        .push(original.commands[0].clone());
    assert!(validate(&qq).is_err());
    qq.group_panels[0] = original;
    qq.group_panels[0].group_openids = vec!["*".into()];
    assert!(validate(&qq).is_err());
}

#[test]
fn limits_and_identity() {
    for (n, expected) in [(20, 1), (21, 2), (999, 50), (1000, 51)] {
        let steps = plan(&Inventory::new(), &groups(n), 0).unwrap();
        assert_eq!(steps.len(), expected);
        let mut targets = Vec::new();
        let mut sizes = BTreeMap::new();
        for step in &steps {
            let (Change::Create(_, batch) | Change::Add(batch)) = &step.change else {
                panic!("unexpected initial change");
            };
            assert!((1..=20).contains(&batch.len()));
            targets.extend(batch.iter().cloned());
            if matches!(step.change, Change::Create(..)) {
                assert!(sizes.insert(&step.marker, 0).is_none());
            }
            *sizes.get_mut(&step.marker).expect("batch before create") += batch.len();
        }
        assert!(sizes.values().all(|size| *size < 1000));
        targets.sort();
        assert_eq!(targets, groups(n).into_keys().collect::<Vec<_>>());
        assert_eq!(
            steps
                .iter()
                .filter(|s| matches!(s.change, Change::Create(..)))
                .count(),
            n.div_ceil(999)
        );
    }
    let mut d = groups(3);
    for items in d.values_mut() {
        items.push(item("help"));
    }
    d.get_mut("g0001").unwrap().reverse();
    d.get_mut("g0002").unwrap()[0].only_admin = true;
    assert_eq!(plan(&Inventory::new(), &d, 0).unwrap().len(), 3);
    assert_eq!(plan(&Inventory::new(), &d, 18).unwrap_err(), (3, 2));
}

#[derive(Default)]
struct Mock {
    records: BTreeMap<String, Value>,
    listed_scopes: BTreeSet<String>,
    writes: Vec<String>,
    fault: Option<&'static str>,
    notify: Option<watch::Sender<u64>>,
}

fn panel_readback(record: &Value) -> Value {
    let mut response = record.clone();
    for item in response["panel"]["items"].as_array_mut().unwrap() {
        if item["only_admin"] == json!(false) {
            item.as_object_mut().unwrap().remove("only_admin");
        }
    }
    response
}

async fn endpoint(
    State(shared): State<Arc<Mutex<Mock>>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let mut mock = shared.lock().unwrap();
    let path = uri
        .path()
        .trim_start_matches("/v2/panels")
        .trim_start_matches('/');
    let id = path.split('/').next().unwrap();
    let ok = |value| (StatusCode::OK, Json(value));
    if uri.path() == "/token" {
        return ok(json!({"access_token":"token","expires_in":7200}));
    }
    if method == Method::GET {
        if !id.is_empty() {
            let detail = panel_readback(&mock.records[id]);
            if mock.fault == Some("manual_edit") {
                mock.fault = None;
                mock.records.get_mut(id).unwrap()["group_openids"] = json!(["manual"]);
            }
            return ok(detail);
        }
        let (_, scope) = url::form_urlencoded::parse(uri.query().unwrap().as_bytes())
            .find(|(key, _)| key == "scope")
            .unwrap();
        let records: Vec<_> = mock
            .records
            .values()
            .filter(|record| record["scope"].as_str() == Some(scope.as_ref()))
            .map(panel_readback)
            .collect();
        mock.listed_scopes.insert(scope.into_owned());
        return if records.is_empty() {
            ok(json!({"is_end":true}))
        } else {
            ok(json!({"records":records,"is_end":true}))
        };
    }
    let mut value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let op = value["op"].as_str().unwrap_or(method.as_str());
    mock.writes.push(op.to_string());
    if let Some(sender) = mock.notify.take() {
        sender.send_replace(1);
    }
    if method == Method::POST {
        let id = format!("p{}", mock.writes.len());
        let fault = mock.fault.take();
        if fault == Some("unauthorized") {
            return (StatusCode::UNAUTHORIZED, Json(json!({"code":401})));
        }
        value["panel_id"] = json!(id);
        value["version"] = json!(1);
        let targets = value["group_openids"].as_array_mut().unwrap();
        assert!((1..=20).contains(&targets.len()));
        if fault == Some("empty") {
            targets.clear();
        }
        if fault == Some("partial") {
            targets.truncate(1);
        }
        if fault != Some("unknown") {
            mock.records.insert(id.clone(), value);
        }
        if fault == Some("missing_created_id") {
            return ok(json!({}));
        }
        if fault.is_some() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"code":30001,"message":"redacted"})),
            );
        }
        return ok(json!({"panel_id":id}));
    }
    if method == Method::DELETE {
        mock.records.remove(id).unwrap();
        return ok(json!({}));
    }
    let panel = mock.records.get_mut(id).unwrap();
    if path.ends_with("/target") {
        let groups = panel["group_openids"].as_array_mut().unwrap();
        let change = value["group_openids"].as_array().unwrap();
        assert!((1..=20).contains(&change.len()));
        if op == "add" {
            groups.extend_from_slice(change);
        } else {
            groups.retain(|g| !change.contains(g));
        }
        return ok(json!({}));
    }
    panel["panel"] = value["panel"].clone();
    panel["version"] = json!(panel["version"].as_u64().unwrap() + 1);
    ok(json!({"version":panel["version"]}))
}

async fn setup() -> (
    OpenApiClient,
    Arc<Mutex<Mock>>,
    Journal,
    watch::Sender<u64>,
    watch::Receiver<u64>,
) {
    let mock = Arc::new(Mutex::new(Mock::default()));
    let router = Router::new().fallback(endpoint).with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = url::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let token = TokenManager::with_client_and_endpoint(
        reqwest::Client::new(),
        base.join("token").unwrap(),
        "mock",
        secrecy::SecretString::from("secret"),
    );
    let api = OpenApiClient::with_base_url(base, token).unwrap();
    let (tx, rx) = watch::channel(0);
    (
        api,
        mock,
        Journal::open(Path::new(":memory:"), "app".into()).unwrap(),
        tx,
        rx,
    )
}

#[test]
fn reports_decode_context_without_response_values() {
    use qqbot_protocol::{
        ApiError,
        panel::{PanelPage, PanelScope},
    };
    use tracing_subscriber::layer::SubscriberExt as _;

    let buffer = crate::logging::live::LogBuffer::default();
    let missing = serde_json::from_str::<PanelPage>("{}").unwrap_err();
    let invalid = serde_json::from_str::<PanelPage>(r#"{"is_end":"private-payload"}"#).unwrap_err();
    assert!(invalid.to_string().contains("private-payload"));
    tracing::subscriber::with_default(tracing_subscriber::registry().with(buffer.layer()), || {
        for source in [missing, invalid] {
            super::sync::report(&ApiError::PanelDecode {
                operation: "list",
                scope: PanelScope::Group,
                source,
            });
        }
    });

    let logs = buffer.snapshot(None, 10, None, None);
    assert_eq!(logs.entries.len(), 2);
    assert_eq!(logs.entries[0].fields["missing_field"], "is_end");
    for entry in logs.entries {
        assert_eq!(entry.fields["operation"], "list");
        assert_eq!(entry.fields["scope"], "group");
        assert_eq!(entry.fields["category"], "Data");
        assert!(
            !entry
                .fields
                .values()
                .any(|value| value.contains("private-payload"))
        );
    }
}

#[tokio::test]
async fn missing_create_id_is_logged_with_context_and_recovers_by_readback() {
    use tracing::instrument::WithSubscriber as _;
    use tracing_subscriber::{Layer as _, filter::LevelFilter, layer::SubscriberExt as _};

    let (api, mock, mut db, _tx, rx) = setup().await;
    mock.lock().unwrap().fault = Some("missing_created_id");
    let desired = groups(1);
    let buffer = crate::logging::live::LogBuffer::default();
    let subscriber =
        tracing_subscriber::registry().with(buffer.layer().with_filter(LevelFilter::WARN));
    reconcile(&api, &mut db, &desired, &rx)
        .with_subscriber(subscriber)
        .await
        .unwrap();

    let logs = buffer.snapshot(None, 10, None, None);
    let log = logs
        .entries
        .iter()
        .find(|entry| entry.message == "QQ panel response could not be decoded")
        .unwrap();
    assert_eq!(log.fields["operation"], "create");
    assert_eq!(log.fields["scope"], "group");
    assert_eq!(log.fields["missing_field"], "panel_id");
    assert!(db.pending().unwrap().is_none());
    let owned = db.load().unwrap();
    assert_eq!(
        owned.values().next().unwrap().groups,
        Groups::from(["g0000".into()])
    );
    reconcile(&api, &mut db, &desired, &rx).await.unwrap();
    assert_eq!(mock.lock().unwrap().writes, ["POST"]);
}

#[tokio::test]
async fn sparse_panel_responses_allow_creation_and_recheck() {
    let (api, mock, mut db, _tx, rx) = setup().await;
    let mut admin = item("admin");
    admin.only_admin = true;
    let commands = vec![item("ping"), admin];
    let d = Desired::from([("g0000".into(), commands.clone())]);

    reconcile(&api, &mut db, &d, &rx).await.unwrap();
    let owned = db.load().unwrap();
    assert_eq!(owned.len(), 1);
    let panel = owned.values().next().unwrap();
    assert_eq!(panel.id, "p1");
    assert_eq!(panel.groups, Groups::from(["g0000".into()]));
    assert_eq!(panel.items, commands);
    assert!(db.pending().unwrap().is_none());
    {
        let mock = mock.lock().unwrap();
        assert_eq!(
            mock.listed_scopes,
            BTreeSet::from(["c2c".into(), "group".into(), "channel".into(), "dm".into()])
        );
        assert_eq!(mock.records["p1"]["group_openids"], json!(["g0000"]));
    }

    reconcile(&api, &mut db, &d, &rx).await.unwrap();
    assert_eq!(db.load().unwrap(), owned);
    assert_eq!(mock.lock().unwrap().writes, ["POST"]);
}

#[tokio::test]
async fn reuse_migrate_and_retire() {
    let (api, mock, mut db, _tx, rx) = setup().await;
    let mut d = groups(111);
    for items in d.values_mut().skip(100) {
        items.push(item("admin"));
    }
    d.get_mut("g0110").unwrap().push(item("dev"));
    reconcile(&api, &mut db, &d, &rx).await.unwrap();
    {
        let mut m = mock.lock().unwrap();
        assert_eq!(m.records.len(), 3);
        m.writes.sort();
        assert_eq!(
            m.writes,
            ["POST", "POST", "POST", "add", "add", "add", "add"]
        );
        m.writes.clear();
    }
    reconcile(&api, &mut db, &d, &rx).await.unwrap();
    assert_eq!(mock.lock().unwrap().writes, Vec::<String>::new());
    d.insert("g0000".into(), d["g0100"].clone());
    reconcile(&api, &mut db, &d, &rx).await.unwrap();
    assert_eq!(mock.lock().unwrap().writes, ["del", "add"]);
    d.get_mut("g0110").unwrap().push(item("new"));
    reconcile(&api, &mut db, &d, &rx).await.unwrap();
    assert_eq!(mock.lock().unwrap().writes.last().unwrap(), "PUT");
    d.insert("g0110".into(), d["g0100"].clone());
    reconcile(&api, &mut db, &d, &rx).await.unwrap();
    assert_eq!(db.load().unwrap().len(), 2);
    reconcile(&api, &mut db, &Desired::new(), &rx)
        .await
        .unwrap();
    assert!(mock.lock().unwrap().records.is_empty());
}

#[tokio::test]
async fn ambiguous_create_never_replays_and_empty_is_cleaned() {
    for fault in ["empty", "unknown", "partial"] {
        let (api, mock, mut db, _tx, rx) = setup().await;
        mock.lock().unwrap().fault = Some(fault);
        let d = groups(4);
        assert!(reconcile(&api, &mut db, &d, &rx).await.is_err());
        if fault == "empty" {
            assert_eq!(mock.lock().unwrap().writes, ["POST", "DELETE"]);
            assert!(db.load().unwrap().is_empty());
            assert!(db.pending().unwrap().is_none());
            reconcile(&api, &mut db, &d, &rx).await.unwrap();
            assert_eq!(mock.lock().unwrap().writes, ["POST", "DELETE", "POST"]);
        } else if fault == "unknown" {
            assert!(matches!(
                reconcile(&api, &mut db, &d, &rx).await,
                Err(Failure::Unknown)
            ));
            assert_eq!(mock.lock().unwrap().writes, ["POST"]);
        } else {
            assert_eq!(db.load().unwrap().values().next().unwrap().groups.len(), 1);
            reconcile(&api, &mut db, &d, &rx).await.unwrap();
            assert_eq!(mock.lock().unwrap().writes, ["POST", "add"]);
        }
    }
}

#[tokio::test]
async fn changed_generation_and_manual_edits_stop_writes() {
    let (api, mock, mut db, tx, mut rx) = setup().await;
    mock.lock().unwrap().notify = Some(tx.clone());
    assert!(matches!(
        reconcile(&api, &mut db, &groups(21), &rx).await,
        Err(Failure::Stale)
    ));
    rx.borrow_and_update();
    mock.lock().unwrap().records.get_mut("p1").unwrap()["panel"]["remark"] = json!("manual");
    assert!(matches!(
        reconcile(&api, &mut db, &groups(21), &rx).await,
        Err(Failure::Conflict)
    ));
    assert_eq!(mock.lock().unwrap().writes, ["POST"]);
}

#[tokio::test]
async fn restart_recovers_created_panel_and_checks_returned_id() {
    let (api, mock, _, _tx, rx) = setup().await;
    let path = std::env::temp_dir().join(format!("bkmqb-{}.db", uuid::Uuid::new_v4()));
    let open = || Journal::open(&path, "app".into()).unwrap();
    let d = groups(2);
    let step = plan(&Inventory::new(), &d, 0).unwrap().remove(0);
    open().begin(&step).unwrap();
    let panel = json!({"panel_id":"original","scope":"group","target_type":"specific","version":1,
        "group_openids":["g0001","g0000"],"panel":{"items":[item("ping")],"remark":step.marker}});
    mock.lock()
        .unwrap()
        .records
        .insert("original".into(), panel);
    reconcile(&api, &mut open(), &d, &rx).await.unwrap();
    assert!(open().pending().unwrap().is_none());
    assert_eq!(open().load().unwrap()[&step.marker].id, "original");
    assert_eq!(mock.lock().unwrap().writes, Vec::<String>::new());
    let mut second = Journal::open(&path, "other".into()).unwrap();
    assert!(second.other_apps().unwrap());
    assert!(second.load().unwrap().is_empty());
    second.begin(&step).unwrap();
    second.record_response(Some("mismatched")).await.unwrap();
    assert!(matches!(
        reconcile(&api, &mut second, &d, &rx).await,
        Err(Failure::Conflict)
    ));
    assert!(second.load().unwrap().is_empty());
    drop(second);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn full_capacity_protects_migrating_groups_but_retirement_frees_a_slot() {
    let old = Inventory::from([(
        "owned".into(),
        plan::Owned {
            id: "id".into(),
            items: vec![item("ping")],
            groups: groups(2).into_keys().collect(),
        },
    )]);
    let mut d = groups(2);
    d.insert("g0000".into(), vec![item("other")]);
    assert_eq!(plan(&old, &d, 20).unwrap_err(), (1, 0));
    let d = Desired::from([("new".into(), vec![item("other")])]);
    let steps = plan(&old, &d, 20).unwrap();
    assert!(matches!(steps[0].change, Change::Delete));
    assert!(matches!(steps[1].change, Change::Create(..)));
}

#[tokio::test]
async fn publisher_tracks_real_host_prefix_and_disable_without_webui() {
    use plugin_host::{PluginStore, StaticPluginHost};
    let (api, mock, _, _tx, _rx) = setup().await;
    let store = PluginStore::in_memory().unwrap();
    let mut host = StaticPluginHost::new(store.clone());
    let instance = "dev.bkm.ping/default";
    host.register(
        Arc::new(builtin_plugins::PingPlugin::default()),
        instance,
        BTreeMap::new(),
        BTreeSet::from(["message.reply".into()]),
    )
    .await
    .unwrap();
    let manager =
        crate::plugin_management::PluginManager::new(host, store, BTreeMap::new(), BTreeSet::new());
    let app_id = uuid::Uuid::new_v4().to_string();
    let path = std::env::temp_dir().join(format!("{app_id}.db"));
    let journal = Journal::open(&path, app_id.clone()).unwrap();
    let publisher = Publisher {
        app: Some(app_id.clone()),
        api: Some(api),
        database: path.clone(),
        bindings: vec![Binding {
            adapter_id: "qq-official-main".into(),
            group_openids: vec!["g".into()],
            commands: vec![Selection {
                plugin_id: "dev.bkm.ping".into(),
                instance_id: instance.into(),
                name: "ping".into(),
            }],
        }],
    };
    let (stop, signal) = bot_core::shutdown_channel();
    let task =
        tokio::spawn(publisher.run(manager.clone(), signal, std::time::Duration::from_secs(2)));
    let shared = &mock;
    let reader = &journal;
    let wait = |n| async move {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while shared.lock().unwrap().writes.len() < n
                || reader.pending().unwrap().is_some()
                || reader.load().unwrap().len() != n % 2
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    };
    wait(1).await;
    assert!(writer_lock(&app_id).is_err());
    manager.set_command_prefix("!").unwrap();
    wait(2).await;
    manager.set_command_prefix("/").unwrap();
    wait(3).await;
    manager
        .webhook_host()
        .unwrap()
        .set_instance_enabled(instance, false)
        .await
        .unwrap();
    wait(4).await;
    assert_eq!(
        mock.lock().unwrap().writes,
        ["POST", "DELETE", "POST", "DELETE"]
    );
    stop.shutdown();
    task.await.unwrap();
    drop(journal);
    std::fs::remove_file(path).unwrap();
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn unauthorized_create_is_not_replayed_or_left_pending() {
    let (api, mock, mut db, _tx, rx) = setup().await;
    mock.lock().unwrap().fault = Some("unauthorized");
    assert!(matches!(
        reconcile(&api, &mut db, &groups(1), &rx).await,
        Err(Failure::Api(_))
    ));
    assert!(db.pending().unwrap().is_none());
    assert_eq!(mock.lock().unwrap().writes, ["POST"]);
    let guarded = api.with_write_guard(|| false);
    assert!(matches!(
        guarded.delete_panel("existing").await,
        Err(qqbot_protocol::ApiError::InvalidRequest(_))
    ));
    assert_eq!(mock.lock().unwrap().writes, ["POST"]);
}

#[tokio::test]
async fn unrelated_manual_panel_survives_publication_and_batched_withdrawal() {
    let (api, mock, mut db, _tx, rx) = setup().await;
    let manual = json!({"panel_id":"manual","scope":"group","target_type":"specific",
        "version":1,"group_openids":["elsewhere"],"panel":{"items":[item("ping")],"remark":"manual"}});
    mock.lock()
        .unwrap()
        .records
        .insert("manual".into(), manual.clone());
    reconcile(&api, &mut db, &groups(22), &rx).await.unwrap();
    reconcile(&api, &mut db, &groups(1), &rx).await.unwrap();
    assert_eq!(
        mock.lock().unwrap().records["p1"]["group_openids"],
        json!(["g0000"])
    );
    reconcile(&api, &mut db, &Desired::new(), &rx)
        .await
        .unwrap();
    {
        let m = mock.lock().unwrap();
        assert_eq!(m.records, BTreeMap::from([("manual".into(), manual)]));
        assert_eq!(m.writes, ["POST", "add", "del", "del", "DELETE"]);
    }
    let conflict = Desired::from([("elsewhere".into(), vec![item("ping")])]);
    assert!(matches!(
        reconcile(&api, &mut db, &conflict, &rx).await,
        Err(Failure::Conflict)
    ));
    assert_eq!(mock.lock().unwrap().writes.len(), 5);
}

#[test]
fn full_inventory_reuses_and_reclaims_verified_destinations() {
    let owned = |id: &str, name: &str, members: Groups| plan::Owned {
        id: id.into(),
        items: vec![item(name)],
        groups: members,
    };
    let mut old = Inventory::from([(
        "a".into(),
        owned("a", "ping", groups(2).into_keys().collect()),
    )]);
    let mut d = Desired::from([("g0001".into(), vec![item("new")])]);
    let steps = plan(&old, &d, 20).unwrap();
    assert!(matches!(steps[0].change, Change::Remove(_)));
    assert!(matches!(steps[1].change, Change::Replace(_)));
    old.insert("b".into(), owned("b", "new", Groups::from(["b".into()])));
    d.insert("b".into(), vec![item("new")]);
    d.insert("z".into(), vec![item("extra")]);
    let steps = plan(&old, &d, 20).unwrap();
    assert!(matches!(steps[2].change, Change::Add(_)));
    assert!(matches!(steps[3].change, Change::Delete));
    assert!(matches!(steps[4].change, Change::Create(..)));
    let mut d = groups(1000);
    for items in d.values_mut() {
        *items = vec![item("new")];
    }
    let old = Inventory::from([
        (
            "a".into(),
            owned("a", "ping", groups(999).into_keys().collect()),
        ),
        (
            "b".into(),
            owned("b", "ping", Groups::from(["g0999".into()])),
        ),
    ]);
    let steps = plan(&old, &d, 20).unwrap();
    assert_eq!(steps.len(), 2);
    assert!(steps.iter().all(|s| matches!(s.change, Change::Replace(_))));
}

#[tokio::test]
async fn pending_mutations_wait_for_remote_evidence_after_restart() {
    let (api, mock, _, _tx, rx) = setup().await;
    let path = std::env::temp_dir().join(format!("{}.db", uuid::Uuid::new_v4()));
    let open = || Journal::open(&path, "app".into()).unwrap();
    reconcile(&api, &mut open(), &groups(1), &rx).await.unwrap();
    let step = plan(&open().load().unwrap(), &groups(2), 1)
        .unwrap()
        .remove(0);
    open().begin(&step).unwrap();
    assert!(matches!(
        reconcile(&api, &mut open(), &groups(2), &rx).await,
        Err(Failure::Unknown)
    ));
    assert!(open().pending().unwrap().is_some());
    mock.lock().unwrap().records.get_mut("p1").unwrap()["group_openids"] =
        json!(["g0000", "g0001"]);
    reconcile(&api, &mut open(), &groups(2), &rx).await.unwrap();
    assert!(open().pending().unwrap().is_none());
    assert_eq!(mock.lock().unwrap().writes, ["POST"]);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn rechecks_targets_after_inventory_before_deleting() {
    let (api, mock, mut db, _tx, rx) = setup().await;
    reconcile(&api, &mut db, &groups(1), &rx).await.unwrap();
    mock.lock().unwrap().fault = Some("manual_edit");
    assert!(matches!(
        reconcile(&api, &mut db, &Desired::new(), &rx).await,
        Err(Failure::Conflict)
    ));
    assert!(db.pending().unwrap().is_none());
    assert_eq!(mock.lock().unwrap().writes, ["POST"]);
}

#[test]
fn publishing_requires_a_durable_journal() {
    let db = Journal::open(Path::new(":memory:"), "app".into()).unwrap();
    assert!(matches!(db.lease(), Err(Failure::Volatile)));
}

#[test]
fn schedule_reclaims_space_before_an_unrelated_create_and_after_restart() {
    let panel = |name: &str, members: &[&str]| plan::Owned {
        id: name.into(),
        items: vec![item(name)],
        groups: members.iter().map(|s| (*s).to_owned()).collect(),
    };
    let mut old = Inventory::from([
        ("source".into(), panel("x", &["a", "b"])),
        ("existing".into(), panel("y", &["c"])),
    ]);
    let mut d = Desired::from([
        ("a".into(), vec![item("y")]),
        ("b".into(), vec![item("z")]),
        ("c".into(), vec![item("y")]),
        ("0".into(), vec![item("unrelated")]),
    ]);
    let steps = plan(&old, &d, 19).unwrap();
    let mut count = 19;
    for step in &steps {
        match step.change {
            Change::Create(..) => count += 1,
            Change::Delete => count -= 1,
            _ => {}
        }
        assert!(count <= 20);
    }
    let creates: Vec<_> = steps
        .iter()
        .filter_map(|step| match &step.change {
            Change::Create(items, _) => Some(items[0].name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(creates, ["z", "unrelated"]);
    old.get_mut("source").unwrap().groups.clear();
    d.remove("0");
    d.remove("b");
    let moves = BTreeMap::from([("source".into(), Groups::from(["a".into()]))]);
    let steps = plan::plan_moves(&old, &d, 20, &moves).unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].marker, "existing");
    assert_eq!(steps[1].marker, "source");
    assert!(matches!(&steps[0].change, Change::Add(batch) if batch == &Groups::from(["a".into()])));
    assert!(matches!(steps[1].change, Change::Delete));
    let mut changed = d.clone();
    changed.insert("a".into(), vec![item("z")]);
    let resumed = plan::plan_moves(&old, &changed, 20, &moves).unwrap();
    assert_eq!(resumed.len(), 2);
    assert!(resumed.iter().all(|step| step.marker == "source"));
    assert!(matches!(&resumed[0].change, Change::Replace(items) if items == &changed["a"]));
    assert!(matches!(&resumed[1].change, Change::Add(batch) if batch == &moves["source"]));
    old.insert("source".into(), panel("y", &["a"]));
    d.insert("0".into(), vec![item("unrelated")]);
    let steps = plan(&old, &d, 20).unwrap();
    assert!(matches!(steps[0].change, Change::Migrate(_)));
    assert!(matches!(steps[1].change, Change::Add(_)));
    assert!(matches!(steps[2].change, Change::Delete));
    assert!(matches!(steps[3].change, Change::Create(..)));
    assert_eq!(steps.len(), 4);
    assert_eq!(steps[0].marker, steps[2].marker);
    assert_ne!(steps[0].marker, steps[1].marker);
}
