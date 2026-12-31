//! Panel selection and manual input are indistinguishable after QQ message mapping.

use super::*;
use builtin_plugins::AdminPlugin;
use plugin_host::{TrustedAuthorityProvider, TrustedPluginCapabilities};

const INSTANCE: &str = "dev.bkm.panel-test/default";

async fn panel_host(session: &MockSession, grant_reply: bool) -> (StaticPluginHost, PluginStore) {
    let component = base64::engine::general_purpose::STANDARD
        .decode(include_str!("panel/component.b64").trim())
        .unwrap();
    let package = wasm_package(include_str!("panel/plugin.toml"), &component);
    let guest = WasmPlugin::from_package(package).await.unwrap();
    let store = PluginStore::in_memory().unwrap();
    let mut host = StaticPluginHost::new(store.clone()).with_adapter(session.adapter.clone());
    host.register_trusted_with_capabilities(
        Arc::new(AdminPlugin::default()),
        "dev.bkm.admin/test",
        BTreeMap::from([("owners".to_owned(), json!(["owner"]))]),
        TrustedPluginCapabilities::default()
            .with_authority_provider(TrustedAuthorityProvider::Administration),
    )
    .await
    .unwrap();
    let grants = grant_reply
        .then(|| "message.reply".to_owned())
        .into_iter()
        .collect();
    host.register(Arc::new(guest), INSTANCE, BTreeMap::new(), grants)
        .await
        .unwrap();
    let commands = host.panel_commands().unwrap();
    let declared = commands
        .iter()
        .find(|(_, instance, _)| instance == INSTANCE);
    if grant_reply {
        let (plugin, _, command) = declared.unwrap();
        assert_eq!(plugin, "dev.bkm.panel-test");
        assert_eq!(command.name, "查反馈");
        let panel = command.qq_group_panel.as_ref().unwrap();
        assert!(panel.only_admin);
        assert_eq!(panel.description.as_deref(), Some("查看待处理反馈"));
    } else {
        assert!(declared.is_none());
    }
    (host, store)
}

async fn message(session: &mut MockSession, id: &str, room: &str, sender: &str, text: &str) {
    let event = Event::Message(CommonMessage {
        message_id: format!("source-{id}"),
        target: group(room),
        sender: Sender {
            id: sender.to_owned(),
            display_name: None,
        },
        text: text.to_owned(),
        segments: vec![bot_core::MessageSegment::Text {
            text: text.to_owned(),
        }],
        reply_to: None,
    });
    session
        .input
        .send(EventEnvelope {
            id: id.into(),
            adapter: session.adapter.id().clone(),
            delivery_id: None,
            timestamp: Some(chrono::Utc::now()),
            event,
            raw: json!({}),
        })
        .await
        .unwrap();
    assert_eq!(
        timeout(WAIT, session.handled_rx.recv())
            .await
            .unwrap()
            .as_deref(),
        Some(id)
    );
}

#[tokio::test]
async fn group_panel_keeps_message_routing_and_bot_authorization() {
    for grant_reply in [true, false] {
        let mut session = MockSession::start().await;
        let (host, store) = panel_host(&session, grant_reply).await;
        let (shutdown, signal) = shutdown_channel();
        let runtime = RuntimeBuilder::new()
            .adapter(session.adapter.clone())
            .handler(Arc::new(host))
            .build()
            .unwrap();
        let task = tokio::spawn(async move { runtime.run(signal).await.unwrap() });

        message(
            &mut session,
            "leading",
            "first",
            "owner",
            " \u{3000}/查反馈  编号\n42 ",
        )
        .await;
        if grant_reply {
            message(&mut session, "denied", "first", "reader", " /查反馈 机密").await;
            message(&mut session, "manual", "second", "owner", "/查反馈 17").await;
            message(&mut session, "no-prefix", "second", "owner", "查反馈 17").await;
        }
        shutdown.shutdown();
        timeout(WAIT, task).await.unwrap().unwrap();
        session.server.abort();

        let calls = session.mock.requests.lock().unwrap();
        let failures = store.dead_letters(Some(INSTANCE)).unwrap();
        if !grant_reply {
            assert!(calls.is_empty());
            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].event_id, "leading");
            assert!(
                failures[0]
                    .last_error
                    .contains("capability `message.reply` is not granted")
            );
            continue;
        }
        assert_eq!(failures, []);
        let expected = [
            ("groups/first", "source-leading", "反馈： 编号\n42 "),
            ("groups/first", "source-denied", "需要 Bot 管理员权限"),
            ("groups/second", "source-manual", "反馈：17"),
        ];
        assert_eq!(calls.len(), expected.len());
        for ((path, body), (target, source, content)) in calls.iter().zip(expected) {
            assert_eq!(path, target);
            assert_eq!(body["msg_id"], source);
            assert_eq!(body["msg_type"], 0);
            assert_eq!(body["content"], content);
            assert!(body.get("event_id").is_none());
        }
    }
}
