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
