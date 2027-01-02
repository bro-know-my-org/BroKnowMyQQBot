//! Manual QQ group/C2C Markdown diagnostics; credentials come only from the environment.
use std::{
    collections::VecDeque,
    env,
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use adapter_qqbot::{QqWebSocketAdapter, QqWebSocketConfig};
use bot_core::{
    Action, Adapter, AdapterError, CommonMessage, Event, EventEnvelope, EventSender, MessageTarget,
    ReplyAction, RuntimeObserver, shutdown_channel,
};
use qqbot_protocol::{Intents, InteractionEvent, OpenApiClient, OpenApiEnvironment, TokenManager};
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::{
    sync::mpsc,
    time::{interval, timeout},
};

const ALLOW: &str = "BKMQB_QQ_MD_PROBE_ALLOWED_USER_IDS";
const IMAGE: &str = "https://guild-1251316161.cos.ap-guangzhou.myqcloud.com/miniapp/icons/qq_guild_developer_doc.png";
const BUTTON: &str = "bkm-md-probe:callback";
const LIMIT: usize = 1024;
const USAGE: &str = "/md-test [basic|buttons|callback|styles|image|experimental|pages|callback-pages]（仅 QQ 群/C2C；翻页回复新消息）";

#[derive(Debug)]
struct Allowed(Vec<String>);
impl Allowed {
    fn parse(value: &str) -> Result<Self, &'static str> {
        let ids: Vec<_> = value.split(',').map(str::trim).map(str::to_owned).collect();
        if ids.len() > 128
            || ids.iter().any(|id| {
                id.is_empty()
                    || id.len() > 256
                    || id.chars().any(|c| c.is_whitespace() || c.is_control())
            })
        {
            return Err(
                "set BKMQB_QQ_MD_PROBE_ALLOWED_USER_IDS to comma-separated sender IDs or explicit *; no network started",
            );
        }
        if ids.iter().any(|id| id == "*") && ids.len() != 1 {
            return Err("wildcard * must be the only allowlist entry; no network started");
        }
        Ok(Self(ids))
    }
    fn contains(&self, id: &str) -> bool {
        !id.is_empty() && self.0.iter().any(|allowed| allowed == "*" || allowed == id)
    }
}

fn command(text: &str) -> Option<&str> {
    let mut words = text.split_whitespace();
    if words.next()? != "/md-test" {
        return None;
    }
    let case = words.next().unwrap_or("");
    if words.next().is_some() {
        return None;
    }
    [
        "",
        "basic",
        "buttons",
        "callback",
        "callback-pages",
        "styles",
        "image",
        "experimental",
        "pages",
        "page1",
        "page2",
        "page3",
    ]
    .contains(&case)
    .then_some(case)
}

fn message_command(message: &CommonMessage) -> Option<&str> {
    let text = message.text.trim_start();
    if matches!(message.target, MessageTarget::Group { .. }) && text.starts_with("<@") {
        let (id, remainder) = text
            .strip_prefix("<@!")
            .or_else(|| text.strip_prefix("<@"))?
            .split_once('>')?;
        if id.is_empty()
            || id.len() > 64
            || !id.bytes().all(|byte| byte.is_ascii_digit())
            || !remainder.starts_with(char::is_whitespace)
        {
            return None;
        }
        return command(remainder);
    }
    command(text)
}

fn remember(entries: &mut VecDeque<String>, key: String) -> bool {
    if entries.contains(&key) {
        return false;
    }
    if entries.len() == LIMIT {
        entries.pop_front();
    }
    entries.push_back(key);
    true
}

fn button(id: &str, label: &str, style: u8, kind: u8, data: &str) -> Value {
    let mut action = json!({"type":kind,"permission":{"type":2},"data":data});
    if kind == 2 {
        action["enter"] = json!(true);
    }
    json!({"id":id,"render_data":{"label":label,"visited_label":label,"style":style},"action":action})
}

fn keyboard(rows: Vec<Vec<Value>>) -> Value {
    json!({"content":{"rows":rows.into_iter().map(|buttons| json!({"buttons":buttons})).collect::<Vec<_>>()}})
}

fn payload(case: &str, message: &CommonMessage, image: &str, callback: &str) -> Value {
    let mut result = json!({"target":message.target,"reply_to":message.message_id,"body":{"content":match case {
        "buttons" => "# 跳转与指令按钮\n第一行跳转 QQ 官网；第二行发送 /md-test basic。",
        "callback" => "# 回调按钮\n点击后仅回应互动事件；请查看安全状态日志，不会编辑旧消息。",
        "styles" => "# 按钮样式探测\n分别尝试 style 0、1、3、4；显示效果和资格以客户端与平台为准。",
        "experimental" => "# 实验语法探测\n以下均为探测项，不保证支持。\n行内代码：`hello`\n```text\ncode block\n```\n| 项目 | 值 |\n| --- | --- |\n| pipe table | probe |",
        _ => "# Markdown 基线\n这是一条 **加粗** 文本。\n> 引用文本\n- 列表第一项\n- 列表第二项\n\n请人工确认渲染；API 接受不等于渲染成功。"
    }}});
    let keys = match case {
        "buttons" => Some(keyboard(vec![
            vec![button(
                "bkm-md-probe:link",
                "QQ 官网",
                0,
                0,
                "https://www.qq.com",
            )],
            vec![button(
                "bkm-md-probe:command",
                "发送 basic",
                1,
                2,
                "/md-test basic",
            )],
        ])),
        "callback" => Some(keyboard(vec![vec![button(
            BUTTON,
            "回调 ACK 探测",
            1,
            1,
            callback,
        )]])),
        "styles" => Some(keyboard(
            [0, 1, 3, 4]
                .into_iter()
                .map(|style| {
                    vec![button(
                        &format!("bkm-md-probe:style-{style}"),
                        &format!("style {style}"),
                        style,
                        2,
                        "/md-test basic",
                    )]
                })
                .collect(),
        )),
        _ => None,
    };
    if let Some(keys) = keys {
        result["keyboard"] = keys;
    }
    if case == "image" {
        result["body"] = json!({"content":format!("# 图片探测\n![官方文档图片 #320px #320px]({image})\n请人工确认图片渲染。"),"force_verify_image_resource":true});
    }
    if let Some(page) = match case {
        "pages" | "page1" => Some(1),
        "page2" => Some(2),
        "page3" => Some(3),
        _ => None,
    } {
        result["body"] = json!({"content":format!("# 翻页测试：第 {page}/3 页\n\n这是第 {page} 页的正文。\n\n点击按钮后回复新一页消息，旧消息保留。")});
        let mut buttons = Vec::new();
        if page > 1 {
            buttons.push(button(
                "page-prev",
                "上一页",
                0,
                2,
                &format!("/md-test page{}", page - 1),
            ));
        }
        if page < 3 {
            buttons.push(button(
                "page-next",
                "下一页",
                1,
                2,
                &format!("/md-test page{}", page + 1),
            ));
        }
        result["keyboard"] = keyboard(vec![buttons]);
    }
    result
}

struct Probe {
    allowed: Allowed,
    image: String,
    session: String,
    counter: u64,
    seen: VecDeque<String>,
    issued: VecDeque<(String, MessageTarget)>,
}

impl Probe {
    fn callback_page(
        &mut self,
        target: &MessageTarget,
        page: u8,
        reply_to: Option<&str>,
    ) -> Action {
        let next = page % 3 + 1;
        self.counter += 1;
        let data = format!("bkm-md-probe:{}:{}:page{next}", self.session, self.counter);
        if self.issued.len() == LIMIT {
            self.issued.pop_front();
        }
        self.issued.push_back((data.clone(), target.clone()));
        let mut payload = json!({
            "target": target,
            "body": {"content": format!("# 纯回调翻页：第 {page}/3 页\n\n点击后不会发送聊天指令；Bot确认点击后直接发送新页。\n\n下一页是第 {next} 页，原消息保留。")},
            "keyboard": keyboard(vec![vec![button(BUTTON, "下一页", 1, 1, &data)]])
        });
        if let Some(reply_to) = reply_to {
            payload["reply_to"] = json!(reply_to);
        }
        Action::Platform {
            name: "qq.message.markdown".to_owned(),
            payload,
        }
    }

    fn callback_followup(&mut self, event: &EventEnvelope) -> Option<Action> {
        let data = event.raw["d"]["data"]["resolved"]["button_data"].as_str()?;
        let page: u8 = data.rsplit_once(":page")?.1.parse().ok()?;
        if !(1..=3).contains(&page) {
            return None;
        }
        let target = self
            .issued
            .iter()
            .find(|(issued, _)| issued == data)?
            .1
            .clone();
        Some(self.callback_page(&target, page, None))
    }

    fn action(&mut self, event: &EventEnvelope) -> Option<Action> {
        if let Event::Message(message) = &event.event {
            if !self.allowed.contains(&message.sender.id) {
                return None;
            }
            let case = message_command(message)?;
            if !remember(&mut self.seen, format!("message:{}", message.message_id)) {
                return None;
            }
            if !matches!(
                message.target,
                MessageTarget::Group { .. } | MessageTarget::Private { .. }
            ) {
                eprintln!("command ignored: unsupported target (only QQ group/C2C)");
                return None;
            }
            if case.is_empty() {
                return Some(Action::Reply(ReplyAction {
                    target: message.target.clone(),
                    source_message_id: message.message_id.clone(),
                    content: USAGE.to_owned(),
                }));
            }
            if case == "callback-pages" {
                return Some(self.callback_page(&message.target, 1, Some(&message.message_id)));
            }
            self.counter += 1;
            let data = format!("bkm-md-probe:{}:{}", self.session, self.counter);
            if case == "callback" {
                if self.issued.len() == LIMIT {
                    self.issued.pop_front();
                }
                self.issued
                    .push_back((data.clone(), message.target.clone()));
            }
            return Some(Action::Platform {
                name: "qq.message.markdown".to_owned(),
                payload: payload(case, message, &self.image, &data),
            });
        }
        if event.raw.get("t")?.as_str()? != "INTERACTION_CREATE" {
            return None;
        }
        let interaction: InteractionEvent =
            serde_json::from_value(event.raw.get("d")?.clone()).ok()?;
        interaction.validate().ok()?;
        if interaction.interaction_type != 11 {
            return None;
        }
        let (actor, target) = match interaction.scene.as_deref() {
            Some("group") => (
                interaction.group_member_openid.as_deref()?,
                MessageTarget::Group {
                    group_id: interaction.group_openid.clone()?,
                },
            ),
            Some("c2c") => (
                interaction.user_openid.as_deref()?,
                MessageTarget::Private {
                    user_id: interaction.user_openid.clone()?,
                },
            ),
            _ => return None,
        };
        if !self.allowed.contains(actor) {
            return None;
        }
        let resolved = interaction.data.as_ref()?.resolved.as_ref()?;
        let data = resolved.get("button_data")?.as_str()?;
        if resolved.get("button_id")?.as_str()? != BUTTON
            || !data.starts_with("bkm-md-probe:")
            || !self
                .issued
                .iter()
                .any(|(issued, origin)| issued == data && origin == &target)
            || !remember(&mut self.seen, format!("interaction:{}", interaction.id))
        {
            return None;
        }
        Some(Action::Platform {
            name: "qq.interaction.respond".to_owned(),
            payload: json!({"interaction_id":interaction.id,"code":0}),
        })
    }

    async fn handle(
        &mut self,
        adapter: &impl Adapter,
        event: &EventEnvelope,
    ) -> Result<(), AdapterError> {
        let action = self.action(event);
        if event.raw["t"] == "INTERACTION_CREATE" {
            eprintln!(
                "INTERACTION_CREATE received; probe_match={}",
                action.is_some()
            );
        }
        if let Some(action) = action {
            let (case, scope) = if let Event::Message(message) = &event.event {
                (
                    message_command(message)
                        .filter(|case| !case.is_empty())
                        .unwrap_or("usage"),
                    match message.target {
                        MessageTarget::Group { .. } => "group",
                        _ => "c2c",
                    },
                )
            } else {
                (
                    "callback",
                    if event.raw["d"]["scene"] == "group" {
                        "group"
                    } else {
                        "c2c"
                    },
                )
            };
            let kind = match &action {
                Action::Platform { name, .. } if name == "qq.interaction.respond" => {
                    "interaction ACK"
                }
                Action::Platform { .. } => "Markdown send",
                _ => "usage reply",
            };
            match adapter.execute(action).await {
                Ok(_) => {
                    eprintln!(
                        "case={case} scope={scope} {kind}: API succeeded (rendering requires manual verification)"
                    );
                    if kind == "interaction ACK" {
                        if let Some(page) = self.callback_followup(event) {
                            send_callback_page(adapter, page, scope).await;
                        }
                    }
                }
                Err(error) => {
                    let (http, code) = error_codes(&error);
                    eprintln!(
                        "case={case} scope={scope} {kind}: {}; http={http:?} code={code:?}; no example retry",
                        safe_error(&error)
                    );
                }
            }
        }
        // Every delivery, including ignored/duplicate/failed actions, is terminal here.
        // This source commit is distinct from the one-time interaction API ACK.
        adapter.event_handled(event).await
    }
}

async fn send_callback_page(adapter: &impl Adapter, action: Action, scope: &str) {
    match adapter.execute(action).await {
        Ok(_) => eprintln!("case=callback-pages scope={scope} page send: API succeeded"),
        Err(error) => {
            let (http, code) = error_codes(&error);
            eprintln!(
                "case=callback-pages scope={scope} page send: {}; http={http:?} code={code:?}; no example retry",
                safe_error(&error)
            );
        }
    }
}

fn error_codes(error: &AdapterError) -> (Option<u16>, Option<i64>) {
    let AdapterError::Action(text) = error else {
        return (None, None);
    };
    // Parse only fixed prefixes emitted by ApiError, never search its message field.
    if let Some(rest) = text.strip_prefix("QQ OpenAPI returned HTTP ") {
        let Some((status, rest)) = rest.split_once("; code=") else {
            return (None, None);
        };
        let http = status
            .split_whitespace()
            .next()
            .and_then(|number| number.parse().ok())
            .filter(|number| (100..=599).contains(number));
        let code = rest
            .strip_prefix("Some(")
            .and_then(|rest| rest.split_once("), message="))
            .and_then(|(number, _)| number.parse().ok());
        (http, code)
    } else if let Some(rest) = text.strip_prefix("QQ OpenAPI returned platform error ") {
        (
            None,
            rest.split_once(": ")
                .and_then(|(number, _)| number.parse().ok()),
        )
    } else {
        (None, None)
    }
}

fn safe_error(error: &AdapterError) -> &'static str {
    match error {
        AdapterError::Configuration(_) => "configuration/permission error",
        AdapterError::Transport(_) => "transport error",
        AdapterError::ActionUnknown(_) => "result unknown",
        AdapterError::Action(_) => "action rejected or failed",
        AdapterError::EventQueueClosed => "event queue closed",
        AdapterError::EventAdapterMismatch { .. } => "event adapter mismatch",
    }
}

fn required(name: &'static str) -> Result<String, &'static str> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or(name)
}

async fn run() -> Result<(), &'static str> {
    // Check the explicit allowlist before constructing clients or touching credentials.
    let allowed = Allowed::parse(&env::var(ALLOW).unwrap_or_default())?;
    let app_id = required("BKMQB_QQ_OFFICIAL_APP_ID")?;
    let secret = SecretString::from(required("BKMQB_QQ_OFFICIAL_APP_SECRET")?.into_boxed_str());
    let image = env::var("BKMQB_QQ_MD_PROBE_IMAGE_URL").unwrap_or_else(|_| IMAGE.to_owned());
    let image_url = url::Url::parse(&image).map_err(|_| "invalid probe image URL")?;
    if image_url.scheme() != "https"
        || image_url.host_str().is_none()
        || !image_url.username().is_empty()
        || image_url.password().is_some()
        || image.len() > 2048
        || image
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "()[]<>".contains(c))
    {
        return Err(
            "BKMQB_QQ_MD_PROBE_IMAGE_URL must be an HTTPS image URL without credentials or Markdown delimiters",
        );
    }
    let tokens =
        TokenManager::new(app_id, secret).map_err(|_| "token client initialization failed")?;
    let api = OpenApiClient::new(OpenApiEnvironment::Production, tokens)
        .map_err(|_| "OpenAPI initialization failed")?;
    let config = QqWebSocketConfig {
        intents: Intents::empty().with_group_and_c2c().with_interactions(),
        ..QqWebSocketConfig::default()
    };
    let adapter = QqWebSocketAdapter::new(config, api);
    let observer = RuntimeObserver::new();
    let (sender, mut receiver) = mpsc::channel(64);
    let sender = EventSender::new(sender, adapter.id().clone(), observer.clone())
        .map_err(|_| "event sender initialization failed")?;
    let (shutdown, signal) = shutdown_channel();
    let mut probe = Probe {
        allowed,
        image,
        session: format!(
            "{:x}-{:x}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| "invalid system time")?
                .as_nanos()
        ),
        counter: 0,
        seen: VecDeque::new(),
        issued: VecDeque::new(),
    };
    if let Ok(user) = env::var("BKMQB_QQ_MD_PROBE_BOOTSTRAP_C2C") {
        if !probe.allowed.contains(&user)
            || user.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("bootstrap C2C user must be permitted by the explicit allowlist");
        }
        let page = probe.callback_page(&MessageTarget::Private { user_id: user }, 1, None);
        send_callback_page(&adapter, page, "c2c").await;
    }
    let service = async {
        tokio::try_join!(adapter.run(sender, signal), async {
            while let Some(event) = receiver.recv().await {
                probe.handle(&adapter, &event).await?;
            }
            Ok::<(), AdapterError>(())
        })
        .map(|_| ())
    };
    tokio::pin!(service);
    let mut tick = interval(Duration::from_millis(250));
    let mut online = false;
    eprintln!("markdown_probe starting: QQ group/C2C + INTERACTION; Ctrl-C to stop");
    loop {
        tokio::select! {
            result = &mut service => return result.map_err(|error| safe_error(&error)),
            result = tokio::signal::ctrl_c() => {
                shutdown.shutdown();
                result.map_err(|_| "Ctrl-C handler failed")?;
                break;
            }
            _ = tick.tick() => {
                let ready = observer.snapshot().adapters.get(adapter.id().as_str()).is_some_and(|state| state.online);
                if ready != online { eprintln!("Gateway {}", if ready { "ready" } else { "not ready" }); online = ready; }
            }
        }
    }
    timeout(Duration::from_secs(20), &mut service)
        .await
        .map_err(|_| "shutdown drain timed out; pending action results may be unknown")?
        .map_err(|error| safe_error(&error))?;
    eprintln!("markdown_probe stopped");
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("markdown_probe: {error}\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bot_core::{AdapterId, EventId, Sender};
    #[test]
    fn pagination_buttons_route_to_adjacent_pages() {
        let Event::Message(message) = message("").event else {
            unreachable!()
        };
        let first = payload("pages", &message, IMAGE, "");
        let middle = payload("page2", &message, IMAGE, "");
        let last = payload("page3", &message, IMAGE, "");
        let rows = |body: &Value| {
            body["keyboard"]["content"]["rows"][0]["buttons"]
                .as_array()
                .unwrap()
                .clone()
        };
        assert_eq!(rows(&first).len(), 1);
        assert_eq!(rows(&first)[0]["action"]["data"], "/md-test page2");
        assert_eq!(rows(&middle)[0]["action"]["data"], "/md-test page1");
        assert_eq!(rows(&middle)[1]["action"]["data"], "/md-test page3");
        assert_eq!(rows(&last).len(), 1);
        assert_eq!(rows(&last)[0]["action"]["data"], "/md-test page2");
        assert_eq!(command("/md-test page3"), Some("page3"));
        assert!(command("/md-test page4").is_none());
    }
    fn message(text: &str) -> EventEnvelope {
        EventEnvelope {
            id: EventId::new("event"),
            adapter: AdapterId::new("test"),
            delivery_id: Some(1),
            timestamp: None,
            raw: Value::Null,
            event: Event::Message(CommonMessage {
                message_id: "source".to_owned(),
                target: MessageTarget::Private {
                    user_id: "allowed".to_owned(),
                },
                sender: Sender {
                    id: "allowed".to_owned(),
                    display_name: None,
                },
                text: text.to_owned(),
                segments: vec![],
                reply_to: None,
            }),
        }
    }
    fn probe() -> Probe {
        Probe {
            allowed: Allowed::parse("allowed").unwrap(),
            image: IMAGE.to_owned(),
            session: "offline".to_owned(),
            counter: 0,
            seen: VecDeque::new(),
            issued: VecDeque::new(),
        }
    }
    fn interaction(data: &str, actor: &str) -> EventEnvelope {
        let mut event = message("");
        event.event = Event::Request(Value::Null);
        event.raw = json!({"t":"INTERACTION_CREATE","d":{"id":"interaction","type":11,"scene":"c2c","timestamp":"2026-11-16T00:00:00Z","user_openid":actor,"data":{"type":11,"resolved":{"button_id":BUTTON,"button_data":data}}}});
        event
    }
    #[test]
    fn strict_commands_and_explicit_allowlist() {
        for input in [
            "/md-tests",
            "hello /md-test",
            "/md-test basic extra",
            "/md-test unknown",
            "/MD-test",
        ] {
            assert!(command(input).is_none());
        }
        assert_eq!(command(" /md-test basic \n"), Some("basic"));
        for input in ["", " , ", "allowed,", "*,allowed"] {
            assert!(Allowed::parse(input).is_err());
        }
        assert!(Allowed::parse("*").unwrap().contains("new-group-openid"));
        assert!(!Allowed::parse("*").unwrap().contains(""));
        let mut event = message("/md-test basic");
        if let Event::Message(message) = &mut event.event {
            message.sender.id = "stranger".to_owned();
        }
        assert!(probe().action(&event).is_none());
        assert!(matches!(
            probe().action(&message("/md-test")),
            Some(Action::Reply(_))
        ));
        let mut event = message("<@!12345> /md-test basic");
        assert!(probe().action(&event).is_none()); // Never strip mentions in C2C.
        if let Event::Message(message) = &mut event.event {
            message.target = MessageTarget::Group {
                group_id: "group".to_owned(),
            };
            assert_eq!(message_command(message), Some("basic"));
            for text in [
                "<@!bot> /md-test basic",
                "<@!123>/md-test basic",
                "<@!123> <@!456> /md-test basic",
            ] {
                message.text = text.to_owned();
                assert!(message_command(message).is_none());
            }
        }
    }

    #[test]
    fn safe_error_codes_exclude_remote_text() {
        for (text, expected) in [
            (
                "QQ OpenAPI returned HTTP 400 Bad Request; code=Some(40034025), message=Some(\"private\")",
                (Some(400), Some(40034025)),
            ),
            (
                "QQ OpenAPI returned HTTP 403 Forbidden; code=None, message=Some(\"code=Some(999)\")",
                (Some(403), None),
            ),
            (
                "QQ OpenAPI returned platform error 11253: private",
                (None, Some(11253)),
            ),
            (
                "private message QQ OpenAPI returned HTTP 400; code=Some(123)",
                (None, None),
            ),
        ] {
            assert_eq!(
                error_codes(&AdapterError::Action(text.to_owned())),
                expected
            );
        }
    }
    #[test]
    fn isolated_payloads_keep_source_context_and_button_types() {
        let Event::Message(message) = message("").event else {
            unreachable!()
        };
        for case in [
            "basic",
            "buttons",
            "callback",
            "styles",
            "image",
            "experimental",
        ] {
            let body = payload(case, &message, IMAGE, "bkm-md-probe:offline");
            assert_eq!(body["reply_to"], "source");
            assert_eq!(
                body["target"],
                json!({"scope":"private","user_id":"allowed"})
            );
            let rows = &body["keyboard"]["content"]["rows"];
            match case {
                "basic" => {
                    assert!(body.get("keyboard").is_none());
                    assert!(!body["body"]["content"].as_str().unwrap().contains("http"));
                }
                "buttons" => {
                    assert_eq!(rows[0]["buttons"][0]["action"]["type"], 0);
                    assert_eq!(
                        rows[1]["buttons"][0]["action"],
                        json!({"type":2,"permission":{"type":2},"data":"/md-test basic","enter":true})
                    );
                }
                "callback" => assert_eq!(rows[0]["buttons"][0]["action"]["type"], 1),
                "styles" => assert_eq!(
                    rows.as_array()
                        .unwrap()
                        .iter()
                        .map(|row| row["buttons"][0]["render_data"]["style"].as_u64().unwrap())
                        .collect::<Vec<_>>(),
                    [0, 1, 3, 4]
                ),
                "image" => {
                    assert_eq!(body["body"]["force_verify_image_resource"], true);
                    assert!(body["body"]["content"].as_str().unwrap().contains(IMAGE));
                }
                _ => assert!(body["body"]["content"].as_str().unwrap().contains("```")),
            }
        }
    }
    #[test]
    fn callback_authentication_and_deduplication() {
        let mut probe = probe();
        probe.action(&message("/md-test callback")).unwrap();
        let data = probe.issued[0].0.clone();
        for mut event in [
            interaction("foreign", "allowed"),
            interaction(&data, "stranger"),
        ] {
            assert!(probe.action(&event).is_none());
            event.raw["d"]["user_openid"] = json!("allowed");
            event.raw["d"]["data"]["resolved"]["button_id"] = json!("foreign");
            assert!(probe.action(&event).is_none());
        }
        let event = interaction(&data, "allowed");
        let mut group = event.clone();
        group.raw["d"]["scene"] = json!("group");
        group.raw["d"]["group_openid"] = json!("test-group");
        group.raw["d"]["group_member_openid"] = json!("allowed");
        assert!(probe.action(&group).is_none()); // C2C-issued button cannot authorize a group.
        probe.issued.push_back((
            data.clone(),
            MessageTarget::Group {
                group_id: "test-group".to_owned(),
            },
        ));
        group.raw["d"]["id"] = json!("group-interaction");
        group.raw["d"]["group_member_openid"] = json!("stranger");
        assert!(probe.action(&group).is_none()); // Never fall back to user_openid in group scenes.
        group.raw["d"]["group_member_openid"] = json!("allowed");
        assert!(probe.action(&group).is_some());
        let Some(Action::Platform { name, payload }) = probe.action(&event) else {
            panic!("expected ACK")
        };
        assert_eq!(name, "qq.interaction.respond");
        assert_eq!(payload, json!({"interaction_id":"interaction","code":0}));
        assert!(probe.action(&event).is_none());
        assert!(probe.action(&message("/md-test callback")).is_none());
        for index in 0..=LIMIT {
            remember(&mut probe.seen, index.to_string());
        }
        assert_eq!(probe.seen.len(), LIMIT);
    }

    #[derive(Debug)]
    struct RecordingAdapter {
        id: AdapterId,
        sent: std::sync::atomic::AtomicUsize,
        committed: std::sync::atomic::AtomicUsize,
        succeed: bool,
        actions: std::sync::Mutex<Vec<Action>>,
    }
    #[async_trait::async_trait]
    impl Adapter for RecordingAdapter {
        fn id(&self) -> &AdapterId {
            &self.id
        }
        fn platform(&self) -> &'static str {
            "qq.official"
        }
        async fn run(
            &self,
            _: EventSender,
            _: bot_core::ShutdownSignal,
        ) -> Result<(), AdapterError> {
            Ok(())
        }
        async fn execute(&self, action: Action) -> Result<bot_core::ActionResult, AdapterError> {
            self.sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.actions.lock().unwrap().push(action);
            if self.succeed {
                return Ok(bot_core::ActionResult {
                    message_id: None,
                    raw: Value::Null,
                });
            }
            Err(AdapterError::ActionUnknown(
                "must never be logged".to_owned(),
            ))
        }
        async fn event_handled(&self, _: &EventEnvelope) -> Result<(), AdapterError> {
            self.committed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
    }
    #[tokio::test]
    async fn duplicate_ack_is_not_sent_but_every_delivery_is_committed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let adapter = RecordingAdapter {
            id: AdapterId::new("test"),
            sent: AtomicUsize::new(0),
            committed: AtomicUsize::new(0),
            succeed: false,
            actions: std::sync::Mutex::new(Vec::new()),
        };
        let mut probe = probe();
        probe.action(&message("/md-test callback")).unwrap();
        let event = interaction(&probe.issued[0].0, "allowed");
        probe.handle(&adapter, &event).await.unwrap();
        probe.handle(&adapter, &event).await.unwrap();
        probe.handle(&adapter, &message("unrelated")).await.unwrap();
        assert_eq!(adapter.sent.load(Ordering::Relaxed), 1);
        assert_eq!(adapter.committed.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn callback_pagination_acknowledges_before_sending_once_without_a_command() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for succeed in [false, true] {
            let adapter = RecordingAdapter {
                id: AdapterId::new("test"),
                sent: AtomicUsize::new(0),
                committed: AtomicUsize::new(0),
                succeed,
                actions: std::sync::Mutex::new(Vec::new()),
            };
            let mut probe = probe();
            let Some(Action::Platform { payload, .. }) =
                probe.action(&message("/md-test callback-pages"))
            else {
                panic!("missing initial page")
            };
            let button = &payload["keyboard"]["content"]["rows"][0]["buttons"][0];
            assert_eq!(button["action"]["type"], 1);
            assert!(button["action"].get("enter").is_none());
            let data = button["action"]["data"].as_str().unwrap();
            let event = interaction(data, "allowed");
            probe.handle(&adapter, &event).await.unwrap();
            probe.handle(&adapter, &event).await.unwrap();
            let actions = adapter.actions.lock().unwrap();
            assert_eq!(actions.len(), if succeed { 2 } else { 1 });
            assert!(
                matches!(&actions[0], Action::Platform { name, .. } if name == "qq.interaction.respond")
            );
            if succeed {
                let Action::Platform { name, payload } = &actions[1] else {
                    panic!("missing next page")
                };
                assert_eq!(name, "qq.message.markdown");
                assert!(
                    payload["body"]["content"]
                        .as_str()
                        .unwrap()
                        .contains("第 2/3 页")
                );
                assert!(payload.get("reply_to").is_none());
                assert_eq!(
                    payload["keyboard"]["content"]["rows"][0]["buttons"][0]["action"]["type"],
                    1
                );
            }
            assert_eq!(adapter.committed.load(Ordering::Relaxed), 2);
        }
    }
}
