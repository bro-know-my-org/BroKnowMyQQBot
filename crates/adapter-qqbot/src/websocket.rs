//! QQ Gateway WebSocket state machine and action executor.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use bot_core::{
    Action, ActionResult, Adapter, AdapterError, AdapterId, EventEnvelope, EventSendError,
    EventSender, MediaAttachment, MessageTarget, ShutdownSignal,
};
use futures_util::{SinkExt, StreamExt};
use qqbot_protocol::{
    ApiError, AudioControlRequest, AuthError, C2cStreamMessageRequest, ChannelMessageRequest,
    CreateChannelRequest, CreateDirectMessageRequest, CreateForumThreadRequest,
    CreateGroupJoinStrategyRequest, CreateGuildAnnouncementRequest, CreatePanelRequest,
    CreateScheduleRequest, GatewayPayload, GenerateShareLinkRequest, GroupMuteMemberOperation,
    GuildApiPermissionDemandRequest, GuildListQuery, GuildMemberPageRequest,
    GuildMembersMuteRequest, GuildMuteRequest, GuildRoleMemberPageRequest, GuildRoleMemberRequest,
    GuildRoleMutation, InlineMediaUploadRequest, Intents, InteractionResponseRequest,
    ListSchedulesQuery, MediaFileType, MediaUploadFinalizeRequest, MediaUploadRequest,
    MessageRequest, MessageResponse, OpCode, OpenApiClient, PageRequest, PanelListRequest,
    ReactionEmoji, ReactionUsersRequest, RemoveGuildMemberRequest, ReviewGroupJoinRequest,
    SetGroupMuteRequest, UpdateBotMenuRequest, UpdateChannelPermissionsRequest,
    UpdateChannelRequest, UpdateGroupJoinStrategyRequest, UpdateGroupJoinStrategyWhitelistRequest,
    UpdatePanelRequest, UpdatePanelTargetsRequest, UpdateScheduleRequest, UploadPartFinishRequest,
    UploadPrepareRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    net::TcpStream,
    sync::{Mutex, Semaphore},
    time::{Instant, MissedTickBehavior, interval_at, sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{self, Message, protocol::WebSocketConfig},
};
use tracing::{debug, info, warn};

use crate::mapping::{MappingError, map_dispatch};

const MAX_INLINE_MEDIA_BYTES: usize = 8 * 1024 * 1024;
const MAX_QUEUED_INLINE_MEDIA_BYTES: usize = 16 * 1024 * 1024;

const HELLO_TIMEOUT: Duration = Duration::from_secs(15);
const MIN_RECONNECT_DELAY: Duration = Duration::from_millis(100);
const MAX_PENDING_DISPATCHES: usize = 1024;
const MAX_GATEWAY_MESSAGE_BYTES: usize = 1024 * 1024;
const MESSAGE_LOG_TARGET: &str = "bkm::messages";
type GatewaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone)]
pub struct QqWebSocketConfig {
    pub adapter_id: AdapterId,
    pub intents: Intents,
    pub shard: [u32; 2],
    pub log_message_content: bool,
    pub reconnect_min_delay: Duration,
    pub reconnect_max_delay: Duration,
}

impl Default for QqWebSocketConfig {
    fn default() -> Self {
        Self {
            adapter_id: AdapterId::new("qq-official-main"),
            intents: Intents::empty().with_group_and_c2c(),
            shard: [0, 1],
            log_message_content: false,
            reconnect_min_delay: Duration::from_secs(1),
            reconnect_max_delay: Duration::from_secs(30),
        }
    }
}

#[derive(Debug)]
pub struct QqWebSocketAdapter {
    config: QqWebSocketConfig,
    api: OpenApiClient,
    actions: QqActionExecutor,
    session: Mutex<SessionState>,
}

impl QqWebSocketAdapter {
    pub fn new(mut config: QqWebSocketConfig, api: OpenApiClient) -> Self {
        config.reconnect_min_delay = config.reconnect_min_delay.max(MIN_RECONNECT_DELAY);
        config.reconnect_max_delay = config.reconnect_max_delay.max(config.reconnect_min_delay);
        Self {
            actions: QqActionExecutor::new(
                config.adapter_id.clone(),
                api.clone(),
                config.log_message_content,
            ),
            config,
            api,
            session: Mutex::new(SessionState::default()),
        }
    }

    async fn run_forever(
        &self,
        events: EventSender,
        mut shutdown: ShutdownSignal,
    ) -> Result<(), AdapterError> {
        let mut backoff = ReconnectBackoff::default();
        loop {
            if shutdown.is_shutdown() {
                return Ok(());
            }
            events.mark_not_ready();
            let connection_result = self
                .run_connection(&events, &mut shutdown, &mut backoff)
                .await;
            events.mark_not_ready();
            match connection_result {
                Ok(ConnectionExit::Shutdown) => return Ok(()),
                Err(ConnectionError::EventAdapterMismatch { expected, actual }) => {
                    return Err(AdapterError::EventAdapterMismatch { expected, actual });
                }
                Err(ConnectionError::EventQueueClosed) => {
                    return Err(AdapterError::EventQueueClosed);
                }
                Err(error) if error.is_fatal() => {
                    return Err(AdapterError::Configuration(error.to_string()));
                }
                Ok(ConnectionExit::Reconnect) => {
                    warn!(adapter_id = %self.config.adapter_id, "QQ Gateway requested reconnect");
                }
                Err(error) => {
                    warn!(adapter_id = %self.config.adapter_id, error = %error, "QQ Gateway connection stopped");
                }
            }

            let delay = backoff.next_delay(
                self.config.reconnect_min_delay,
                self.config.reconnect_max_delay,
            );
            warn!(adapter_id = %self.config.adapter_id, delay_ms = delay.as_millis(), "retrying QQ Gateway connection after backoff");
            tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = sleep(delay) => {}
            }
        }
    }

    async fn run_connection(
        &self,
        events: &EventSender,
        shutdown: &mut ShutdownSignal,
        backoff: &mut ReconnectBackoff,
    ) -> Result<ConnectionExit, ConnectionError> {
        let Some((mut socket, heartbeat_duration)) = self.connect_authenticated(shutdown).await?
        else {
            return Ok(ConnectionExit::Shutdown);
        };
        let mut heartbeat = interval_at(Instant::now() + heartbeat_duration, heartbeat_duration);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut heartbeat_acknowledged = true;

        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    let _ = socket.close(None).await;
                    return Ok(ConnectionExit::Shutdown);
                }
                _ = heartbeat.tick() => {
                    if !heartbeat_acknowledged {
                        return Err(ConnectionError::HeartbeatAckMissing);
                    }
                    let seq = self.session.lock().await.last_received;
                    send_json(&mut socket, &OutboundPayload { op: OpCode::HEARTBEAT, d: seq }).await?;
                    heartbeat_acknowledged = false;
                }
                message = socket.next() => {
                    let Some(message) = message else {
                        return Err(ConnectionError::ConnectionClosed);
                    };
                    match message? {
                        Message::Text(text) => {
                            let payload: GatewayPayload = serde_json::from_str(text.as_str())?;
                            match payload.op {
                                OpCode::HEARTBEAT_ACK => heartbeat_acknowledged = true,
                                OpCode::HEARTBEAT => {
                                    let seq = self.session.lock().await.last_received;
                                    send_json(&mut socket, &OutboundPayload { op: OpCode::HEARTBEAT, d: seq }).await?;
                                    heartbeat_acknowledged = false;
                                }
                                OpCode::RECONNECT => return Ok(ConnectionExit::Reconnect),
                                OpCode::INVALID_SESSION => {
                                    self.session.lock().await.clear();
                                    return Ok(ConnectionExit::Reconnect);
                                }
                                OpCode::DISPATCH => {
                                    if self.handle_dispatch(payload, events).await? {
                                        backoff.connected();
                                    }
                                }
                                other => debug!(opcode = other.value(), "ignoring unsupported QQ Gateway opcode"),
                            }
                        }
                        Message::Binary(bytes) => {
                            let payload: GatewayPayload = serde_json::from_slice(&bytes)?;
                            match payload.op {
                                OpCode::HEARTBEAT_ACK => heartbeat_acknowledged = true,
                                OpCode::HEARTBEAT => {
                                    let seq = self.session.lock().await.last_received;
                                    send_json(&mut socket, &OutboundPayload { op: OpCode::HEARTBEAT, d: seq }).await?;
                                    heartbeat_acknowledged = false;
                                }
                                OpCode::RECONNECT => return Ok(ConnectionExit::Reconnect),
                                OpCode::INVALID_SESSION => {
                                    self.session.lock().await.clear();
                                    return Ok(ConnectionExit::Reconnect);
                                }
                                OpCode::DISPATCH => {
                                    if self.handle_dispatch(payload, events).await? {
                                        backoff.connected();
                                    }
                                }
                                other => debug!(opcode = other.value(), "ignoring unsupported QQ Gateway opcode"),
                            }
                        }
                        Message::Ping(payload) => socket.send(Message::Pong(payload)).await?,
                        Message::Pong(_) | Message::Frame(_) => {}
                        Message::Close(frame) => {
                            if let Some(frame) = frame {
                                let code: u16 = frame.code.into();
                                let reason = frame.reason.to_string();
                                warn!(adapter_id = %self.config.adapter_id, code, reason, "QQ Gateway closed WebSocket");
                                if matches!(code, 4006 | 4007 | 4009) {
                                    self.session.lock().await.clear();
                                    return Ok(ConnectionExit::Reconnect);
                                }
                                if is_fatal_close_code(code) {
                                    return Err(ConnectionError::FatalClose { code, reason });
                                }
                            }
                            return Err(ConnectionError::ConnectionClosed);
                        }
                    }
                }
            }
        }
    }

    async fn connect_authenticated(
        &self,
        shutdown: &mut ShutdownSignal,
    ) -> Result<Option<(GatewaySocket, Duration)>, ConnectionError> {
        let gateway = tokio::select! {
            () = shutdown.cancelled() => return Ok(None),
            gateway = self.api.gateway() => gateway?,
        };
        validate_gateway_url(&gateway.url)?;
        info!(adapter_id = %self.config.adapter_id, "connecting to QQ Gateway");
        let (mut socket, _) = tokio::select! {
            () = shutdown.cancelled() => return Ok(None),
            connected = timeout(
                HELLO_TIMEOUT,
                connect_async_with_config(
                    &gateway.url,
                    Some(
                        WebSocketConfig::default()
                            .max_message_size(Some(MAX_GATEWAY_MESSAGE_BYTES))
                            .max_frame_size(Some(MAX_GATEWAY_MESSAGE_BYTES)),
                    ),
                    false,
                ),
            ) => connected
                .map_err(|_| ConnectionError::ConnectTimeout)??,
        };

        let hello = tokio::select! {
            () = shutdown.cancelled() => return Ok(None),
            hello = timeout(HELLO_TIMEOUT, socket.next()) => hello
                .map_err(|_| ConnectionError::HelloTimeout)?
                .ok_or(ConnectionError::ClosedBeforeHello)??,
        };
        let hello = decode_message(hello)?;
        if hello.op != OpCode::HELLO {
            return Err(ConnectionError::UnexpectedOpcode {
                expected: OpCode::HELLO,
                actual: hello.op,
            });
        }
        let heartbeat_interval = hello
            .d
            .get("heartbeat_interval")
            .and_then(Value::as_u64)
            .filter(|interval| (1_000..=3_600_000).contains(interval))
            .ok_or(ConnectionError::InvalidHeartbeatInterval)?;

        let token = self.api.access_token().await?;
        let resume = self.session.lock().await.prepare_connection();
        if let Some(resume) = resume {
            send_json(
                &mut socket,
                &OutboundPayload {
                    op: OpCode::RESUME,
                    d: ResumeData {
                        token: format!("QQBot {}", token.expose()),
                        session_id: resume.session_id,
                        seq: resume.seq,
                    },
                },
            )
            .await?;
            debug!(adapter_id = %self.config.adapter_id, "sent QQ Gateway Resume");
        } else {
            send_json(
                &mut socket,
                &OutboundPayload {
                    op: OpCode::IDENTIFY,
                    d: IdentifyData {
                        token: format!("QQBot {}", token.expose()),
                        intents: self.config.intents,
                        shard: self.config.shard,
                        properties: BTreeMap::from([
                            ("$os", std::env::consts::OS),
                            ("$browser", "bro-know-my-qq-bot"),
                            ("$device", "bro-know-my-qq-bot"),
                        ]),
                    },
                },
            )
            .await?;
            debug!(adapter_id = %self.config.adapter_id, "sent QQ Gateway Identify");
        }
        Ok(Some((socket, Duration::from_millis(heartbeat_interval))))
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_dispatch(
        &self,
        payload: GatewayPayload,
        events: &EventSender,
    ) -> Result<bool, ConnectionError> {
        let event_type = payload.t.as_deref().unwrap_or("UNKNOWN");
        let dispatch_event_id = payload.id.as_deref().unwrap_or("-");
        let seq = payload.s.unwrap_or_default();
        if event_type == "READY" {
            let session_id = payload
                .d
                .get("session_id")
                .and_then(Value::as_str)
                .ok_or(ConnectionError::MissingSessionId)?
                .to_owned();
            self.session.lock().await.session_id = Some(session_id);
            info!(
                adapter_id = %self.config.adapter_id,
                seq,
                "QQ Gateway connected"
            );
        } else if event_type == "RESUMED" {
            info!(
                adapter_id = %self.config.adapter_id,
                seq,
                "QQ Gateway session resumed"
            );
        }

        let authenticated = matches!(event_type, "READY" | "RESUMED");
        if authenticated {
            events.mark_ready();
        }
        let mut mapped = match map_dispatch(&self.config.adapter_id, &payload) {
            Ok(mapped) => mapped,
            Err(error) => {
                if let Some(seq) = payload.s {
                    let _ = self.session.lock().await.record_dispatch(seq, false);
                }
                warn!(adapter_id = %self.config.adapter_id, event_type, error = %error, "dropping malformed QQ Gateway dispatch");
                return Ok(authenticated);
            }
        };
        if let Some(seq) = payload.s {
            let record = self
                .session
                .lock()
                .await
                .record_dispatch(seq, mapped.is_some())?;
            match record {
                DispatchRecord::Accepted(delivery_id) => {
                    if let Some(event) = &mut mapped {
                        event.delivery_id = delivery_id;
                    }
                }
                DispatchRecord::Duplicate => return Ok(authenticated),
            }
        }
        if let Some(event) = mapped {
            let event_id = event.id.clone();
            let (message_scope, message_log) = match &event.event {
                bot_core::Event::Message(message) => (
                    message_scope_name(&message.target),
                    self.config
                        .log_message_content
                        .then(|| MessageLog::from(message)),
                ),
                _ => ("other", None),
            };
            if let Err(error) = events.try_send(event) {
                if let Some(seq) = payload.s {
                    self.session.lock().await.rollback_dispatch(seq);
                }
                return Err(match error {
                    EventSendError::QueueClosed => ConnectionError::EventQueueClosed,
                    EventSendError::QueueFull => ConnectionError::EventQueueBackpressure,
                    EventSendError::AdapterMismatch { expected, actual } => {
                        ConnectionError::EventAdapterMismatch { expected, actual }
                    }
                });
            }
            info!(
                adapter_id = %self.config.adapter_id,
                event_type = %event_type,
                message_scope = %message_scope,
                seq,
                "received QQ message event"
            );
            if let Some(message) = message_log {
                info!(
                    target: MESSAGE_LOG_TARGET,
                    adapter_id = %self.config.adapter_id,
                    event_id = %event_id,
                    event_type = %event_type,
                    message_scope = %message_scope,
                    direction = "inbound",
                    seq,
                    message_id = %message.message_id,
                    sender_id = %message.sender_id,
                    target_id = %message.target_id,
                    content = message.content,
                    "received QQ message content"
                );
            }
            debug!(
                adapter_id = %self.config.adapter_id,
                event_id = %compact_id(event_id.as_str()),
                event_type = %event_type,
                "QQ message event details"
            );
        } else if !matches!(event_type, "READY" | "RESUMED") {
            info!(
                adapter_id = %self.config.adapter_id,
                event_type = %event_type,
                seq,
                "received unmapped QQ Gateway event"
            );
            debug!(
                adapter_id = %self.config.adapter_id,
                event_id = %compact_id(dispatch_event_id),
                event_type = %event_type,
                "unmapped QQ Gateway event details"
            );
        }
        Ok(authenticated)
    }
}

#[derive(Debug)]
pub(crate) struct QqActionExecutor {
    adapter_id: AdapterId,
    api: OpenApiClient,
    log_message_content: bool,
    inline_media_budget: Arc<Semaphore>,
}

#[derive(Debug, Deserialize)]
struct RichMessageAction {
    target: MessageTarget,
    body: Value,
    #[serde(default)]
    keyboard: Option<Value>,
    #[serde(default)]
    reply_to: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MediaUploadAction {
    target: MessageTarget,
    file_type: u8,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    upload_id: Option<String>,
    #[serde(default)]
    file_name: Option<String>,
    #[serde(default)]
    send: bool,
}

#[derive(Debug, Deserialize)]
struct C2cStreamMessageAction {
    user_openid: String,
    #[serde(flatten)]
    request: C2cStreamMessageRequest,
}

#[derive(Debug, Deserialize)]
struct C2cUploadPrepareAction {
    user_openid: String,
    #[serde(flatten)]
    request: UploadPrepareRequest,
}

#[derive(Debug, Deserialize)]
struct GroupUploadPrepareAction {
    group_openid: String,
    #[serde(flatten)]
    request: UploadPrepareRequest,
}

#[derive(Debug, Deserialize)]
struct C2cUploadPartFinishAction {
    user_openid: String,
    #[serde(flatten)]
    request: UploadPartFinishRequest,
}

#[derive(Debug, Deserialize)]
struct GroupUploadPartFinishAction {
    group_openid: String,
    #[serde(flatten)]
    request: UploadPartFinishRequest,
}

#[derive(Debug, Deserialize)]
struct GuildAction {
    guild_id: String,
}

#[derive(Debug, Deserialize)]
struct ChannelAction {
    channel_id: String,
}

#[derive(Debug, Deserialize)]
struct CreateChannelAction {
    guild_id: String,
    body: CreateChannelRequest,
}

#[derive(Debug, Deserialize)]
struct UpdateChannelAction {
    channel_id: String,
    body: UpdateChannelRequest,
}

#[derive(Debug, Deserialize)]
struct GuildMemberListAction {
    guild_id: String,
    #[serde(flatten)]
    page: GuildMemberPageRequest,
}

#[derive(Debug, Deserialize)]
struct GuildRoleMemberListAction {
    guild_id: String,
    role_id: String,
    #[serde(flatten)]
    page: GuildRoleMemberPageRequest,
}

#[derive(Debug, Deserialize)]
struct GuildMemberAction {
    guild_id: String,
    user_id: String,
}

#[derive(Debug, Deserialize)]
struct GuildMuteAction {
    guild_id: String,
    #[serde(flatten)]
    request: GuildMuteRequest,
}

#[derive(Debug, Deserialize)]
struct GuildMemberMuteAction {
    guild_id: String,
    user_id: String,
    #[serde(flatten)]
    request: GuildMuteRequest,
}

#[derive(Debug, Deserialize)]
struct GuildMembersMuteAction {
    guild_id: String,
    #[serde(flatten)]
    request: GuildMembersMuteRequest,
}

#[derive(Debug, Deserialize)]
struct GuildApiPermissionDemandAction {
    guild_id: String,
    #[serde(flatten)]
    request: GuildApiPermissionDemandRequest,
}

#[derive(Debug, Deserialize)]
struct RemoveGuildMemberAction {
    guild_id: String,
    user_id: String,
    #[serde(flatten)]
    request: RemoveGuildMemberRequest,
}

#[derive(Debug, Deserialize)]
struct GuildRoleMutationAction {
    guild_id: String,
    #[serde(flatten)]
    request: GuildRoleMutation,
}

#[derive(Debug, Deserialize)]
struct UpdateGuildRoleAction {
    guild_id: String,
    role_id: String,
    #[serde(flatten)]
    request: GuildRoleMutation,
}

#[derive(Debug, Deserialize)]
struct GuildRoleAction {
    guild_id: String,
    role_id: String,
}

#[derive(Debug, Deserialize)]
#[allow(clippy::struct_field_names)]
struct GuildRoleMemberAction {
    guild_id: String,
    user_id: String,
    role_id: String,
    #[serde(default)]
    channel_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChannelMemberPermissionAction {
    channel_id: String,
    user_id: String,
}

#[derive(Debug, Deserialize)]
struct UpdateChannelMemberPermissionAction {
    channel_id: String,
    user_id: String,
    #[serde(flatten)]
    request: UpdateChannelPermissionsRequest,
}

#[derive(Debug, Deserialize)]
struct ChannelRolePermissionAction {
    channel_id: String,
    role_id: String,
}

#[derive(Debug, Deserialize)]
struct UpdateChannelRolePermissionAction {
    channel_id: String,
    role_id: String,
    #[serde(flatten)]
    request: UpdateChannelPermissionsRequest,
}

#[derive(Debug, Deserialize)]
struct ReactionAction {
    channel_id: String,
    message_id: String,
    emoji_type: u32,
    emoji_id: String,
}

impl ReactionAction {
    fn into_parts(self) -> (String, String, ReactionEmoji) {
        (
            self.channel_id,
            self.message_id,
            ReactionEmoji {
                id: self.emoji_id,
                emoji_type: self.emoji_type,
            },
        )
    }
}

#[derive(Debug, Deserialize)]
struct ReactionUsersAction {
    #[serde(flatten)]
    reaction: ReactionAction,
    #[serde(flatten)]
    page: ReactionUsersRequest,
}

#[derive(Debug, Deserialize)]
struct InteractionResponseAction {
    interaction_id: String,
    #[serde(flatten)]
    request: InteractionResponseRequest,
}

#[derive(Debug, Deserialize)]
struct GroupOpenIdAction {
    group_openid: String,
}

#[derive(Debug, Deserialize)]
struct SetGroupMuteAction {
    group_openid: String,
    members: Vec<GroupMuteMemberOperation>,
}

#[derive(Debug, Deserialize)]
struct GroupJoinRequestListAction {
    group_openid: String,
    #[serde(flatten)]
    page: PageRequest,
}

#[derive(Debug, Deserialize)]
struct ReviewGroupJoinAction {
    group_openid: String,
    member_openid: String,
    #[serde(flatten)]
    request: ReviewGroupJoinRequest,
}

#[derive(Debug, Deserialize)]
struct GroupJoinStrategyAction {
    strategy_id: String,
}

#[derive(Debug, Deserialize)]
struct UpdateGroupJoinStrategyAction {
    strategy_id: String,
    #[serde(flatten)]
    request: UpdateGroupJoinStrategyRequest,
}

#[derive(Debug, Deserialize)]
struct UpdateGroupJoinStrategyWhitelistAction {
    strategy_id: String,
    #[serde(flatten)]
    request: UpdateGroupJoinStrategyWhitelistRequest,
}

#[derive(Debug, Deserialize)]
struct PanelIdAction {
    panel_id: String,
}

#[derive(Debug, Deserialize)]
struct UpdatePanelAction {
    panel_id: String,
    #[serde(flatten)]
    request: UpdatePanelRequest,
}

#[derive(Debug, Deserialize)]
struct UpdatePanelTargetsAction {
    panel_id: String,
    #[serde(flatten)]
    request: UpdatePanelTargetsRequest,
}

#[derive(Debug, Deserialize)]
struct CreateGuildAnnouncementAction {
    guild_id: String,
    #[serde(flatten)]
    request: CreateGuildAnnouncementRequest,
}

#[derive(Debug, Deserialize)]
struct GuildAnnouncementAction {
    guild_id: String,
    message_id: String,
}

#[derive(Debug, Deserialize)]
struct ChannelMessageAction {
    channel_id: String,
    message_id: String,
}

#[derive(Debug, Deserialize)]
struct ListChannelSchedulesAction {
    channel_id: String,
    #[serde(flatten)]
    query: ListSchedulesQuery,
}

#[derive(Debug, Deserialize)]
struct ChannelScheduleAction {
    channel_id: String,
    schedule_id: String,
}

#[derive(Debug, Deserialize)]
struct CreateChannelScheduleAction {
    channel_id: String,
    #[serde(flatten)]
    request: CreateScheduleRequest,
}

#[derive(Debug, Deserialize)]
struct UpdateChannelScheduleAction {
    channel_id: String,
    schedule_id: String,
    #[serde(flatten)]
    request: UpdateScheduleRequest,
}

#[derive(Debug, Deserialize)]
struct ChannelAudioControlAction {
    channel_id: String,
    #[serde(flatten)]
    request: AudioControlRequest,
}

#[derive(Debug, Deserialize)]
struct ChannelThreadAction {
    channel_id: String,
    thread_id: String,
}

#[derive(Debug, Deserialize)]
struct CreateChannelThreadAction {
    channel_id: String,
    #[serde(flatten)]
    request: CreateForumThreadRequest,
}

impl QqActionExecutor {
    pub(crate) fn new(
        adapter_id: AdapterId,
        api: OpenApiClient,
        log_message_content: bool,
    ) -> Self {
        Self {
            adapter_id,
            api,
            log_message_content,
            inline_media_budget: Arc::new(Semaphore::new(MAX_QUEUED_INLINE_MEDIA_BYTES)),
        }
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) async fn execute_action(
        &self,
        action: Action,
    ) -> Result<ActionResult, AdapterError> {
        match action {
            Action::Reply(reply) => {
                let message_scope = message_scope_name(&reply.target);
                let message_log = self
                    .log_message_content
                    .then(|| MessageActionLog::new(&reply.target, reply.content.clone()));
                let result = match &reply.target {
                    MessageTarget::Group { group_id } => {
                        self.api
                            .send_group_message(
                                group_id,
                                &MessageRequest::reply_text(
                                    &reply.source_message_id,
                                    &reply.content,
                                ),
                            )
                            .await
                    }
                    MessageTarget::Private { user_id } => {
                        self.api
                            .send_c2c_message(
                                user_id,
                                &MessageRequest::reply_text(
                                    &reply.source_message_id,
                                    &reply.content,
                                ),
                            )
                            .await
                    }
                    MessageTarget::Channel { channel_id } => {
                        self.api
                            .send_channel_message(
                                channel_id,
                                &ChannelMessageRequest::text(reply.content)
                                    .with_reply_to(reply.source_message_id),
                            )
                            .await
                    }
                    MessageTarget::GuildDirect { guild_id } => {
                        self.api
                            .send_direct_message(
                                guild_id,
                                &ChannelMessageRequest::text(reply.content)
                                    .with_reply_to(reply.source_message_id),
                            )
                            .await
                    }
                };
                self.complete_message_action("message.reply", message_scope, result, message_log)
            }
            Action::SendMessage(message) => {
                let message_scope = message_scope_name(&message.target);
                let message_log = self
                    .log_message_content
                    .then(|| MessageActionLog::new(&message.target, message.content.clone()));
                let result = match &message.target {
                    MessageTarget::Group { group_id } => {
                        self.api
                            .send_group_message(group_id, &MessageRequest::text(&message.content))
                            .await
                    }
                    MessageTarget::Private { user_id } => {
                        self.api
                            .send_c2c_message(user_id, &MessageRequest::text(&message.content))
                            .await
                    }
                    MessageTarget::Channel { channel_id } => {
                        self.api
                            .send_channel_message(
                                channel_id,
                                &ChannelMessageRequest::text(message.content),
                            )
                            .await
                    }
                    MessageTarget::GuildDirect { guild_id } => {
                        self.api
                            .send_direct_message(
                                guild_id,
                                &ChannelMessageRequest::text(message.content),
                            )
                            .await
                    }
                };
                self.complete_message_action("message.send", message_scope, result, message_log)
            }
            Action::ReplyMedia(reply) => {
                self.execute_inline_media(
                    reply.target,
                    Some(reply.source_message_id),
                    reply.attachment,
                    reply.caption,
                )
                .await
            }
            Action::SendMedia(send) => {
                self.execute_inline_media(send.target, None, send.attachment, send.caption)
                    .await
            }
            Action::Recall {
                target,
                message_id,
                hide_tip,
            } => {
                let result = match &target {
                    MessageTarget::Group { group_id } => {
                        self.api.recall_group_message(group_id, &message_id).await
                    }
                    MessageTarget::Private { user_id } => {
                        self.api.recall_c2c_message(user_id, &message_id).await
                    }
                    MessageTarget::Channel { channel_id } => {
                        self.api
                            .recall_channel_message(channel_id, &message_id, hide_tip)
                            .await
                    }
                    MessageTarget::GuildDirect { guild_id } => {
                        self.api
                            .recall_direct_message(guild_id, &message_id, hide_tip)
                            .await
                    }
                };
                self.complete_unit_action("message.recall", message_scope_name(&target), result)
            }
            Action::Platform { name, payload } => {
                self.execute_platform_action(&name, payload).await
            }
        }
    }

    async fn execute_inline_media(
        &self,
        target: MessageTarget,
        reply_to: Option<String>,
        attachment: MediaAttachment,
        caption: Option<String>,
    ) -> Result<ActionResult, AdapterError> {
        if matches!(
            target,
            MessageTarget::Channel { .. } | MessageTarget::GuildDirect { .. }
        ) {
            return Err(AdapterError::Action(
                "QQ guild inline media is not supported".to_owned(),
            ));
        }
        if caption.as_deref().is_some_and(|value| !value.is_empty()) {
            return Err(AdapterError::Action(
                "QQ media messages do not support a caption in the same action".to_owned(),
            ));
        }
        let file_type = image_file_type(&attachment)?;
        if attachment.data().len() > MAX_INLINE_MEDIA_BYTES {
            return Err(AdapterError::Action(
                "QQ inline image exceeds the 8 MiB limit".to_owned(),
            ));
        }
        let permits = u32::try_from(attachment.data().len()).map_err(|_| {
            AdapterError::Action("QQ inline image exceeds the media budget".to_owned())
        })?;
        let budget = Arc::clone(&self.inline_media_budget)
            .try_acquire_many_owned(permits)
            .map_err(|_| {
                AdapterError::Action("QQ inline media byte budget is exhausted".to_owned())
            })?;
        let data = attachment.into_data();
        let (request, _budget) = tokio::task::spawn_blocking(move || {
            (
                InlineMediaUploadRequest::from_bytes(file_type, &data),
                budget,
            )
        })
        .await
        .map_err(|error| {
            AdapterError::Action(format!("QQ inline media encoding task failed: {error}"))
        })?;
        let request = request.map_err(|error| AdapterError::Action(error.to_owned()))?;
        let action_kind = if reply_to.is_some() {
            "media.reply"
        } else {
            "media.send"
        };
        let upload = match &target {
            MessageTarget::Group { group_id } => {
                self.api.upload_group_inline_media(group_id, &request).await
            }
            MessageTarget::Private { user_id } => {
                self.api.upload_c2c_inline_media(user_id, &request).await
            }
            MessageTarget::Channel { .. } | MessageTarget::GuildDirect { .. } => {
                unreachable!("guild target returned above")
            }
        }
        .map_err(|error| map_action_error(&error))?;
        let message = match reply_to {
            Some(message_id) => MessageRequest::media(upload.file_info).with_reply_to(message_id),
            None => MessageRequest::media(upload.file_info),
        };
        let result = match &target {
            MessageTarget::Group { group_id } => {
                self.api.send_group_message(group_id, &message).await
            }
            MessageTarget::Private { user_id } => {
                self.api.send_c2c_message(user_id, &message).await
            }
            MessageTarget::Channel { .. } | MessageTarget::GuildDirect { .. } => {
                unreachable!("guild target returned above")
            }
        };
        self.complete_message_action(action_kind, message_scope_name(&target), result, None)
    }

    async fn execute_platform_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.message.markdown" | "qq.message.markdown.once" | "qq.message.ark" => {
                self.execute_rich_message(name, payload).await
            }
            "qq.dms.create" => {
                let request: CreateDirectMessageRequest = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api.create_direct_message_session(&request).await,
                )
            }
            "qq.media.upload" => self.execute_media_upload(payload).await,
            _ if is_stream_upload_action(name) => {
                self.execute_stream_upload_action(name, payload).await
            }
            "qq.bot.profile.get" | "qq.group.info.get" | "qq.group.bot-state.get" => {
                self.execute_profile_action(name, payload).await
            }
            "qq.bot.share-link.create" | "qq.bot.menu.get" | "qq.bot.menu.update" => {
                self.execute_bot_configuration_action(name, payload).await
            }
            "qq.bot.panel.list"
            | "qq.bot.panel.create"
            | "qq.bot.panel.get"
            | "qq.bot.panel.update"
            | "qq.bot.panel.delete"
            | "qq.bot.panel.target.update" => self.execute_panel_action(name, payload).await,
            _ if is_channel_content_action(name) => {
                self.execute_channel_content_action(name, payload).await
            }
            _ if is_audio_forum_action(name) => {
                self.execute_audio_forum_action(name, payload).await
            }
            "qq.interaction.respond" | "qq.interaction.respond.managed" => {
                self.execute_interaction_response(name, payload).await
            }
            "qq.guild.message-setting.get"
            | "qq.guild.mute.set"
            | "qq.guild.member.mute.set"
            | "qq.guild.members.mute.set"
            | "qq.guild.api-permission.list"
            | "qq.guild.api-permission.demand" => {
                self.execute_guild_control_action(name, payload).await
            }
            "qq.guild.list" | "qq.guild.get" | "qq.channel.list" | "qq.channel.get"
            | "qq.channel.create" | "qq.channel.update" | "qq.channel.delete" => {
                self.execute_channel_action(name, payload).await
            }
            "qq.channel.online-count"
            | "qq.guild.member.list"
            | "qq.guild.member.get"
            | "qq.guild.member.remove"
            | "qq.guild.role.member.list"
            | "qq.guild.role.list"
            | "qq.guild.role.create"
            | "qq.guild.role.update"
            | "qq.guild.role.delete"
            | "qq.guild.role.member.add"
            | "qq.guild.role.member.remove"
            | "qq.channel.member.permission.get"
            | "qq.channel.member.permission.update"
            | "qq.channel.role.permission.get"
            | "qq.channel.role.permission.update" => {
                self.execute_guild_management_action(name, payload).await
            }
            "qq.channel.reaction.add"
            | "qq.channel.reaction.remove"
            | "qq.channel.reaction.users" => self.execute_reaction_action(name, payload).await,
            "qq.group.mute.get"
            | "qq.group.mute.set"
            | "qq.group.join-request.list"
            | "qq.group.join-request.review"
            | "qq.group.join-strategy.create"
            | "qq.group.join-strategy.list"
            | "qq.group.join-strategy.update"
            | "qq.group.join-strategy.execute"
            | "qq.group.join-strategy.whitelist"
            | "qq.group.join-strategy.delete" => {
                self.execute_group_management_action(name, payload).await
            }
            _ => Err(AdapterError::Action(format!(
                "unsupported QQ platform Action `{name}`"
            ))),
        }
    }

    async fn execute_interaction_response(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        reject_unknown_object_fields(name, "payload", &payload, &["interaction_id", "code"])?;
        let action: InteractionResponseAction = decode_platform_payload(name, payload)?;
        let result = self
            .api
            .respond_interaction(&action.interaction_id, &action.request)
            .await;
        if name == "qq.interaction.respond.managed" {
            return self.complete_managed_action(name, result.map(|()| ActionResult::default()));
        }
        self.complete_unit_action("qq.interaction.respond", "interaction", result)
    }

    async fn execute_rich_message(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        let action: RichMessageAction = decode_platform_payload(name, payload)?;
        require_object(name, "body", &action.body)?;
        if let Some(keyboard) = &action.keyboard {
            require_object(name, "keyboard", keyboard)?;
        }
        if name == "qq.message.ark" && action.keyboard.is_some() {
            return Err(AdapterError::Action(
                "qq.message.ark does not accept keyboard".to_owned(),
            ));
        }
        if name == "qq.message.markdown.once" {
            return self.execute_managed_markdown(action).await;
        }
        let markdown = name == "qq.message.markdown";
        let message_scope = message_scope_name(&action.target);
        let RichMessageAction {
            target,
            body,
            keyboard,
            reply_to,
        } = action;
        let result = match target {
            MessageTarget::Group { group_id } => {
                let request = if markdown {
                    MessageRequest::markdown(body, keyboard)
                } else {
                    MessageRequest::ark(body)
                };
                let request = match reply_to.as_deref() {
                    Some(reply) => request.with_reply_to(reply),
                    None => request,
                };
                self.api.send_group_message(&group_id, &request).await
            }
            MessageTarget::Private { user_id } => {
                let request = if markdown {
                    MessageRequest::markdown(body, keyboard)
                } else {
                    MessageRequest::ark(body)
                };
                let request = match reply_to.as_deref() {
                    Some(reply) => request.with_reply_to(reply),
                    None => request,
                };
                self.api.send_c2c_message(&user_id, &request).await
            }
            MessageTarget::Channel { channel_id } => {
                let request = if markdown {
                    ChannelMessageRequest::markdown(body, keyboard)
                } else {
                    ChannelMessageRequest::ark(body)
                };
                let request = match reply_to.as_deref() {
                    Some(reply) => request.with_reply_to(reply),
                    None => request,
                };
                self.api.send_channel_message(&channel_id, &request).await
            }
            MessageTarget::GuildDirect { guild_id } => {
                let request = if markdown {
                    ChannelMessageRequest::markdown(body, keyboard)
                } else {
                    ChannelMessageRequest::ark(body)
                };
                let request = match reply_to.as_deref() {
                    Some(reply) => request.with_reply_to(reply),
                    None => request,
                };
                self.api.send_direct_message(&guild_id, &request).await
            }
        };
        self.complete_message_action(
            if markdown {
                "qq.message.markdown"
            } else {
                "qq.message.ark"
            },
            message_scope,
            result,
            None,
        )
    }

    async fn execute_managed_markdown(
        &self,
        action: RichMessageAction,
    ) -> Result<ActionResult, AdapterError> {
        let (group, id) = match &action.target {
            MessageTarget::Group { group_id } => (true, group_id),
            MessageTarget::Private { user_id } => (false, user_id),
            _ => {
                return Err(AdapterError::Action(
                    "QQ Markdown requires a group or C2C target".to_owned(),
                ));
            }
        };
        let request = MessageRequest::markdown(action.body, action.keyboard);
        let request = match action.reply_to {
            Some(reply) => request.with_reply_to(reply),
            None => request,
        };
        let result = self.api.send_chat_message_once(group, id, &request).await;
        self.complete_managed_action(
            "qq.message.markdown.once",
            result.map(|response| ActionResult {
                message_id: response.id,
                raw: Value::Null,
            }),
        )
    }

    async fn execute_media_upload(&self, payload: Value) -> Result<ActionResult, AdapterError> {
        let action: MediaUploadAction = decode_platform_payload("qq.media.upload", payload)?;
        let file_type = MediaFileType::try_from(action.file_type)
            .map_err(|message| AdapterError::Action(message.to_owned()))?;
        let (response, returns_message_id) = match (action.url, action.upload_id) {
            (Some(url), None) => {
                let mut request = MediaUploadRequest::from_url(file_type, url);
                request.srv_send_msg = action.send;
                let response = match &action.target {
                    MessageTarget::Group { group_id } => {
                        self.api.upload_group_media(group_id, &request).await
                    }
                    MessageTarget::Private { user_id } => {
                        self.api.upload_c2c_media(user_id, &request).await
                    }
                    MessageTarget::Channel { .. } | MessageTarget::GuildDirect { .. } => {
                        return Err(AdapterError::Action(
                            "QQ guild media upload is not supported by this endpoint".to_owned(),
                        ));
                    }
                };
                (response, action.send)
            }
            (None, Some(upload_id)) => {
                let mut request =
                    MediaUploadFinalizeRequest::new(file_type, upload_id, action.file_name);
                request.srv_send_msg = action.send;
                let response = match &action.target {
                    MessageTarget::Group { group_id } => {
                        self.api.finalize_group_upload(group_id, &request).await
                    }
                    MessageTarget::Private { user_id } => {
                        self.api.finalize_c2c_upload(user_id, &request).await
                    }
                    MessageTarget::Channel { .. } | MessageTarget::GuildDirect { .. } => {
                        return Err(AdapterError::Action(
                            "QQ guild media upload is not supported by this endpoint".to_owned(),
                        ));
                    }
                };
                (response, action.send)
            }
            (Some(_), Some(_)) => {
                return Err(AdapterError::Action(
                    "QQ media upload must not contain both url and upload_id".to_owned(),
                ));
            }
            (None, None) => {
                return Err(AdapterError::Action(
                    "QQ media upload requires either url or upload_id".to_owned(),
                ));
            }
        };
        let response = response.map_err(|error| map_action_error(&error))?;
        let raw = serde_json::to_value(&response).map_err(|error| {
            AdapterError::ActionUnknown(format!(
                "QQ platform action `qq.media.upload` response could not be encoded: {error}"
            ))
        })?;
        let message_id = returns_message_id
            .then(|| {
                response
                    .message_id()
                    .filter(|message_id| !message_id.trim().is_empty())
                    .map(str::to_owned)
            })
            .flatten();
        Ok(ActionResult { message_id, raw })
    }

    async fn execute_stream_upload_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        reject_stream_upload_action_fields(name, &payload)?;
        match name {
            "qq.c2c.stream-message.send" => {
                let action: C2cStreamMessageAction = decode_platform_payload(name, payload)?;
                let response = self
                    .api
                    .send_c2c_stream_message(&action.user_openid, &action.request)
                    .await
                    .map_err(|error| map_action_error(&error))?;
                let raw = serde_json::to_value(&response).map_err(|error| {
                    AdapterError::ActionUnknown(format!(
                        "QQ platform action `{name}` response could not be encoded: {error}"
                    ))
                })?;
                Ok(ActionResult {
                    message_id: Some(response.id),
                    raw,
                })
            }
            "qq.c2c.upload.prepare" => {
                let action: C2cUploadPrepareAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .prepare_c2c_upload(&action.user_openid, &action.request)
                        .await,
                )
            }
            "qq.group.upload.prepare" => {
                let action: GroupUploadPrepareAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .prepare_group_upload(&action.group_openid, &action.request)
                        .await,
                )
            }
            "qq.c2c.upload.part-finish" => {
                let action: C2cUploadPartFinishAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.c2c.upload.part-finish",
                    "c2c",
                    self.api
                        .finish_c2c_upload_part(&action.user_openid, &action.request)
                        .await,
                )
            }
            "qq.group.upload.part-finish" => {
                let action: GroupUploadPartFinishAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.group.upload.part-finish",
                    "group",
                    self.api
                        .finish_group_upload_part(&action.group_openid, &action.request)
                        .await,
                )
            }
            _ => unreachable!("stream/upload Action dispatcher only calls known names"),
        }
    }

    async fn execute_profile_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.bot.profile.get" => self.complete_typed_action(name, self.api.bot_profile().await),
            "qq.group.info.get" => {
                let action: GroupOpenIdAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.group_info(&action.group_openid).await)
            }
            "qq.group.bot-state.get" => {
                let action: GroupOpenIdAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api.group_bot_state(&action.group_openid).await,
                )
            }
            _ => unreachable!("profile Action dispatcher only calls known names"),
        }
    }

    async fn execute_bot_configuration_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.bot.share-link.create" => {
                reject_unknown_action_fields(name, &payload)?;
                let request: GenerateShareLinkRequest = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.generate_share_link(&request).await)
            }
            "qq.bot.menu.get" => {
                if !matches!(&payload, Value::Object(object) if object.is_empty()) {
                    return Err(AdapterError::Action(format!(
                        "invalid {name} payload: expected an empty JSON object"
                    )));
                }
                self.complete_typed_action(name, self.api.bot_menu().await)
            }
            "qq.bot.menu.update" => {
                reject_unknown_action_fields(name, &payload)?;
                let request: UpdateBotMenuRequest = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.update_bot_menu(&request).await)
            }
            _ => unreachable!("bot-configuration Action dispatcher only calls known names"),
        }
    }

    async fn execute_panel_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.bot.panel.list" => {
                let request: PanelListRequest = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.panels(&request).await)
            }
            "qq.bot.panel.create" => {
                let request: CreatePanelRequest = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.create_panel(&request).await)
            }
            "qq.bot.panel.get" => {
                let action: PanelIdAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.panel(&action.panel_id).await)
            }
            "qq.bot.panel.update" => {
                let action: UpdatePanelAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .update_panel(&action.panel_id, &action.request)
                        .await,
                )
            }
            "qq.bot.panel.delete" => {
                let action: PanelIdAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.bot.panel.delete",
                    "panel",
                    self.api.delete_panel(&action.panel_id).await,
                )
            }
            "qq.bot.panel.target.update" => {
                let action: UpdatePanelTargetsAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.bot.panel.target.update",
                    "panel",
                    self.api
                        .update_panel_targets(&action.panel_id, &action.request)
                        .await,
                )
            }
            _ => unreachable!("panel Action dispatcher only calls known names"),
        }
    }

    async fn execute_guild_control_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.guild.message-setting.get" => {
                reject_unknown_object_fields(name, "payload", &payload, &["guild_id"])?;
                let action: GuildAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api.guild_message_setting(&action.guild_id).await,
                )
            }
            "qq.guild.mute.set" => {
                reject_unknown_object_fields(
                    name,
                    "payload",
                    &payload,
                    &["guild_id", "mute_end_timestamp", "mute_seconds"],
                )?;
                let action: GuildMuteAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.guild.mute.set",
                    "guild",
                    self.api
                        .set_guild_mute(&action.guild_id, &action.request)
                        .await,
                )
            }
            "qq.guild.member.mute.set" => {
                reject_unknown_object_fields(
                    name,
                    "payload",
                    &payload,
                    &["guild_id", "user_id", "mute_end_timestamp", "mute_seconds"],
                )?;
                let action: GuildMemberMuteAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.guild.member.mute.set",
                    "guild",
                    self.api
                        .set_guild_member_mute(&action.guild_id, &action.user_id, &action.request)
                        .await,
                )
            }
            "qq.guild.members.mute.set" => {
                reject_unknown_object_fields(
                    name,
                    "payload",
                    &payload,
                    &["guild_id", "mute_end_timestamp", "mute_seconds", "user_ids"],
                )?;
                let action: GuildMembersMuteAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .set_guild_members_mute(&action.guild_id, &action.request)
                        .await,
                )
            }
            "qq.guild.api-permission.list" => {
                reject_unknown_object_fields(name, "payload", &payload, &["guild_id"])?;
                let action: GuildAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api.guild_api_permissions(&action.guild_id).await,
                )
            }
            "qq.guild.api-permission.demand" => {
                reject_unknown_object_fields(
                    name,
                    "payload",
                    &payload,
                    &["guild_id", "channel_id", "api_identify", "desc"],
                )?;
                if let Some(api_identify) = payload.get("api_identify") {
                    reject_unknown_object_fields(
                        name,
                        "payload.api_identify",
                        api_identify,
                        &["path", "method"],
                    )?;
                }
                let action: GuildApiPermissionDemandAction =
                    decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .demand_guild_api_permission(&action.guild_id, &action.request)
                        .await,
                )
            }
            _ => unreachable!("guild-control Action dispatcher only calls known names"),
        }
    }

    async fn execute_channel_content_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        reject_channel_content_action_fields(name, &payload)?;
        if name.starts_with("qq.guild.announce.") {
            return self.execute_announcement_action(name, payload).await;
        }
        if name.starts_with("qq.channel.pin.") {
            return self.execute_pin_action(name, payload).await;
        }
        self.execute_schedule_action(name, payload).await
    }

    async fn execute_announcement_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.guild.announce.create" => {
                let action: CreateGuildAnnouncementAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .create_guild_announcement(&action.guild_id, &action.request)
                        .await,
                )
            }
            "qq.guild.announce.delete" => {
                let action: GuildAnnouncementAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.guild.announce.delete",
                    "guild",
                    self.api
                        .delete_guild_announcement(&action.guild_id, &action.message_id)
                        .await,
                )
            }
            "qq.guild.announce.clear" => {
                let action: GuildAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.guild.announce.clear",
                    "guild",
                    self.api.clear_guild_announcement(&action.guild_id).await,
                )
            }
            _ => unreachable!("announcement Action dispatcher only calls known names"),
        }
    }

    async fn execute_pin_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.channel.pin.add" => {
                let action: ChannelMessageAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .add_channel_pin(&action.channel_id, &action.message_id)
                        .await,
                )
            }
            "qq.channel.pin.delete" => {
                let action: ChannelMessageAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.channel.pin.delete",
                    "channel",
                    self.api
                        .delete_channel_pin(&action.channel_id, &action.message_id)
                        .await,
                )
            }
            "qq.channel.pin.clear" => {
                let action: ChannelAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.channel.pin.clear",
                    "channel",
                    self.api.clear_channel_pins(&action.channel_id).await,
                )
            }
            "qq.channel.pin.list" => {
                let action: ChannelAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.channel_pins(&action.channel_id).await)
            }
            _ => unreachable!("pin Action dispatcher only calls known names"),
        }
    }

    async fn execute_schedule_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.channel.schedule.list" => {
                let action: ListChannelSchedulesAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .channel_schedules(&action.channel_id, &action.query)
                        .await,
                )
            }
            "qq.channel.schedule.get" => {
                let action: ChannelScheduleAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .channel_schedule(&action.channel_id, &action.schedule_id)
                        .await,
                )
            }
            "qq.channel.schedule.create" => {
                let action: CreateChannelScheduleAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .create_channel_schedule(&action.channel_id, &action.request)
                        .await,
                )
            }
            "qq.channel.schedule.update" => {
                let action: UpdateChannelScheduleAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .update_channel_schedule(
                            &action.channel_id,
                            &action.schedule_id,
                            &action.request,
                        )
                        .await,
                )
            }
            "qq.channel.schedule.delete" => {
                let action: ChannelScheduleAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.channel.schedule.delete",
                    "channel",
                    self.api
                        .delete_channel_schedule(&action.channel_id, &action.schedule_id)
                        .await,
                )
            }
            _ => unreachable!("schedule Action dispatcher only calls known names"),
        }
    }

    async fn execute_audio_forum_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        reject_audio_forum_action_fields(name, &payload)?;
        match name {
            "qq.channel.audio.control" => {
                let action: ChannelAudioControlAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.channel.audio.control",
                    "channel",
                    self.api
                        .control_channel_audio(&action.channel_id, &action.request)
                        .await,
                )
            }
            "qq.channel.mic.join" | "qq.channel.mic.leave" => {
                let action: ChannelAction = decode_platform_payload(name, payload)?;
                let (action_type, result) = if name == "qq.channel.mic.join" {
                    (
                        "qq.channel.mic.join",
                        self.api.join_channel_mic(&action.channel_id).await,
                    )
                } else {
                    (
                        "qq.channel.mic.leave",
                        self.api.leave_channel_mic(&action.channel_id).await,
                    )
                };
                self.complete_unit_action(action_type, "channel", result)
            }
            "qq.channel.thread.list" => {
                let action: ChannelAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.forum_threads(&action.channel_id).await)
            }
            "qq.channel.thread.get" => {
                let action: ChannelThreadAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .forum_thread(&action.channel_id, &action.thread_id)
                        .await,
                )
            }
            "qq.channel.thread.create" => {
                let action: CreateChannelThreadAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .create_forum_thread(&action.channel_id, &action.request)
                        .await,
                )
            }
            "qq.channel.thread.delete" => {
                let action: ChannelThreadAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.channel.thread.delete",
                    "channel",
                    self.api
                        .delete_forum_thread(&action.channel_id, &action.thread_id)
                        .await,
                )
            }
            _ => unreachable!("audio/forum Action dispatcher only calls known names"),
        }
    }

    async fn execute_channel_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.guild.list" => {
                let query = if payload.is_null() {
                    GuildListQuery::default()
                } else {
                    decode_platform_payload(name, payload)?
                };
                self.complete_typed_action(name, self.api.guilds(&query).await)
            }
            "qq.guild.get" => {
                let action: GuildAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.guild(&action.guild_id).await)
            }
            "qq.channel.list" => {
                let action: GuildAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.guild_channels(&action.guild_id).await)
            }
            "qq.channel.get" => {
                let action: ChannelAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.channel(&action.channel_id).await)
            }
            "qq.channel.create" => {
                let action: CreateChannelAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .create_channel(&action.guild_id, &action.body)
                        .await,
                )
            }
            "qq.channel.update" => {
                let action: UpdateChannelAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .update_channel(&action.channel_id, &action.body)
                        .await,
                )
            }
            "qq.channel.delete" => {
                let action: ChannelAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.channel.delete",
                    "channel",
                    self.api.delete_channel(&action.channel_id).await,
                )
            }
            _ => unreachable!("channel Action dispatcher only calls known names"),
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn execute_guild_management_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.channel.online-count" => {
                let action: ChannelAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .channel_online_member_count(&action.channel_id)
                        .await,
                )
            }
            "qq.guild.member.list" => {
                let action: GuildMemberListAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api.guild_members(&action.guild_id, &action.page).await,
                )
            }
            "qq.guild.role.member.list" => {
                let action: GuildRoleMemberListAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .guild_role_members(&action.guild_id, &action.role_id, &action.page)
                        .await,
                )
            }
            "qq.guild.member.get" => {
                let action: GuildMemberAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .guild_member(&action.guild_id, &action.user_id)
                        .await,
                )
            }
            "qq.guild.member.remove" => {
                let action: RemoveGuildMemberAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.guild.member.remove",
                    "guild",
                    self.api
                        .remove_guild_member(&action.guild_id, &action.user_id, &action.request)
                        .await,
                )
            }
            "qq.guild.role.list" => {
                let action: GuildAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.guild_roles(&action.guild_id).await)
            }
            "qq.guild.role.create" => {
                let action: GuildRoleMutationAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .create_guild_role(&action.guild_id, &action.request)
                        .await,
                )
            }
            "qq.guild.role.update" => {
                let action: UpdateGuildRoleAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .update_guild_role(&action.guild_id, &action.role_id, &action.request)
                        .await,
                )
            }
            "qq.guild.role.delete" => {
                let action: GuildRoleAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.guild.role.delete",
                    "guild",
                    self.api
                        .delete_guild_role(&action.guild_id, &action.role_id)
                        .await,
                )
            }
            "qq.guild.role.member.add" | "qq.guild.role.member.remove" => {
                let action: GuildRoleMemberAction = decode_platform_payload(name, payload)?;
                let request = action.channel_id.map_or_else(
                    GuildRoleMemberRequest::default,
                    GuildRoleMemberRequest::for_channel,
                );
                let (action_type, result) = if name == "qq.guild.role.member.add" {
                    (
                        "qq.guild.role.member.add",
                        self.api
                            .add_guild_role_member(
                                &action.guild_id,
                                &action.user_id,
                                &action.role_id,
                                &request,
                            )
                            .await,
                    )
                } else {
                    (
                        "qq.guild.role.member.remove",
                        self.api
                            .remove_guild_role_member(
                                &action.guild_id,
                                &action.user_id,
                                &action.role_id,
                                &request,
                            )
                            .await,
                    )
                };
                self.complete_unit_action(action_type, "guild", result)
            }
            "qq.channel.member.permission.get" => {
                let action: ChannelMemberPermissionAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .channel_member_permissions(&action.channel_id, &action.user_id)
                        .await,
                )
            }
            "qq.channel.member.permission.update" => {
                let action: UpdateChannelMemberPermissionAction =
                    decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.channel.member.permission.update",
                    "channel",
                    self.api
                        .update_channel_member_permissions(
                            &action.channel_id,
                            &action.user_id,
                            &action.request,
                        )
                        .await,
                )
            }
            "qq.channel.role.permission.get" => {
                let action: ChannelRolePermissionAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .channel_role_permissions(&action.channel_id, &action.role_id)
                        .await,
                )
            }
            "qq.channel.role.permission.update" => {
                let action: UpdateChannelRolePermissionAction =
                    decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.channel.role.permission.update",
                    "channel",
                    self.api
                        .update_channel_role_permissions(
                            &action.channel_id,
                            &action.role_id,
                            &action.request,
                        )
                        .await,
                )
            }
            _ => unreachable!("guild management Action dispatcher only calls known names"),
        }
    }

    async fn execute_group_management_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.group.mute.get" | "qq.group.mute.set" => {
                self.execute_group_mute_action(name, payload).await
            }
            "qq.group.join-request.list" | "qq.group.join-request.review" => {
                self.execute_group_join_request_action(name, payload).await
            }
            _ => self.execute_group_join_strategy_action(name, payload).await,
        }
    }

    async fn execute_reaction_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.channel.reaction.add" | "qq.channel.reaction.remove" => {
                let action: ReactionAction = decode_platform_payload(name, payload)?;
                let (channel_id, message_id, emoji) = action.into_parts();
                let (action_type, result) = if name == "qq.channel.reaction.add" {
                    (
                        "qq.channel.reaction.add",
                        self.api
                            .add_channel_message_reaction(&channel_id, &message_id, &emoji)
                            .await,
                    )
                } else {
                    (
                        "qq.channel.reaction.remove",
                        self.api
                            .remove_channel_message_reaction(&channel_id, &message_id, &emoji)
                            .await,
                    )
                };
                self.complete_unit_action(action_type, "channel", result)
            }
            "qq.channel.reaction.users" => {
                let action: ReactionUsersAction = decode_platform_payload(name, payload)?;
                let (channel_id, message_id, emoji) = action.reaction.into_parts();
                self.complete_typed_action(
                    name,
                    self.api
                        .channel_message_reaction_users(
                            &channel_id,
                            &message_id,
                            &emoji,
                            &action.page,
                        )
                        .await,
                )
            }
            _ => unreachable!("reaction Action dispatcher only calls known names"),
        }
    }

    async fn execute_group_mute_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.group.mute.get" => {
                let action: GroupOpenIdAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api.group_mute_setting(&action.group_openid).await,
                )
            }
            "qq.group.mute.set" => {
                let action: SetGroupMuteAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.group.mute.set",
                    "group",
                    self.api
                        .set_group_mute(
                            &action.group_openid,
                            &SetGroupMuteRequest {
                                members: action.members,
                            },
                        )
                        .await,
                )
            }
            _ => unreachable!("group-mute Action dispatcher only calls known names"),
        }
    }

    async fn execute_group_join_request_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.group.join-request.list" => {
                let action: GroupJoinRequestListAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .group_join_requests(&action.group_openid, &action.page)
                        .await,
                )
            }
            "qq.group.join-request.review" => {
                let action: ReviewGroupJoinAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.group.join-request.review",
                    "group",
                    self.api
                        .review_group_join_request(
                            &action.group_openid,
                            &action.member_openid,
                            &action.request,
                        )
                        .await,
                )
            }
            _ => unreachable!("group-join-request Action dispatcher only calls known names"),
        }
    }

    async fn execute_group_join_strategy_action(
        &self,
        name: &str,
        payload: Value,
    ) -> Result<ActionResult, AdapterError> {
        match name {
            "qq.group.join-strategy.create" => {
                let request: CreateGroupJoinStrategyRequest =
                    decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api.create_group_join_strategy(&request).await,
                )
            }
            "qq.group.join-strategy.list" => {
                let request: PageRequest = decode_platform_payload(name, payload)?;
                self.complete_typed_action(name, self.api.group_join_strategies(&request).await)
            }
            "qq.group.join-strategy.update" => {
                let action: UpdateGroupJoinStrategyAction = decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .update_group_join_strategy(&action.strategy_id, &action.request)
                        .await,
                )
            }
            "qq.group.join-strategy.execute" => {
                let action: GroupJoinStrategyAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.group.join-strategy.execute",
                    "group",
                    self.api
                        .execute_group_join_strategy(&action.strategy_id)
                        .await,
                )
            }
            "qq.group.join-strategy.whitelist" => {
                let action: UpdateGroupJoinStrategyWhitelistAction =
                    decode_platform_payload(name, payload)?;
                self.complete_typed_action(
                    name,
                    self.api
                        .update_group_join_strategy_whitelist(&action.strategy_id, &action.request)
                        .await,
                )
            }
            "qq.group.join-strategy.delete" => {
                let action: GroupJoinStrategyAction = decode_platform_payload(name, payload)?;
                self.complete_unit_action(
                    "qq.group.join-strategy.delete",
                    "group",
                    self.api
                        .delete_group_join_strategy(&action.strategy_id)
                        .await,
                )
            }
            _ => unreachable!("group-join-strategy Action dispatcher only calls known names"),
        }
    }

    fn complete_managed_action(
        &self,
        action_type: &str,
        result: Result<ActionResult, ApiError>,
    ) -> Result<ActionResult, AdapterError> {
        match result {
            Ok(result) => {
                info!(adapter_id = %self.adapter_id, action_type, "QQ managed action succeeded");
                Ok(result)
            }
            Err(error) => {
                let error = match error {
                    ApiError::HttpStatus { status, code, .. } if status.is_server_error() => {
                        AdapterError::ActionUnknown(format!("QQ HTTP {status}, code={code:?}"))
                    }
                    ApiError::HttpStatus { status, code, .. } => {
                        AdapterError::Action(format!("QQ HTTP {status}, code={code:?}"))
                    }
                    ApiError::Platform { code, .. } => {
                        AdapterError::Action(format!("QQ platform code={code}"))
                    }
                    error if matches!(map_action_error(&error), AdapterError::ActionUnknown(_)) => {
                        AdapterError::ActionUnknown("QQ response could not be verified".to_owned())
                    }
                    _ => AdapterError::Action("QQ request failed before completion".to_owned()),
                };
                warn!(adapter_id = %self.adapter_id, action_type, error = %error, "QQ managed action failed");
                Err(error)
            }
        }
    }

    fn complete_unit_action(
        &self,
        action_type: &'static str,
        message_scope: &'static str,
        result: Result<(), ApiError>,
    ) -> Result<ActionResult, AdapterError> {
        match result {
            Ok(()) => {
                info!(adapter_id = %self.adapter_id, action_type, message_scope, "QQ platform action succeeded");
                Ok(ActionResult::default())
            }
            Err(error) => {
                warn!(adapter_id = %self.adapter_id, action_type, message_scope, error = %error, "QQ platform action failed");
                Err(map_action_error(&error))
            }
        }
    }

    fn complete_typed_action<T>(
        &self,
        action_type: &str,
        result: Result<T, ApiError>,
    ) -> Result<ActionResult, AdapterError>
    where
        T: Serialize,
    {
        match result {
            Ok(result) => {
                let raw = serde_json::to_value(result).map_err(|error| {
                    AdapterError::ActionUnknown(format!(
                        "QQ platform action `{action_type}` response could not be encoded: {error}"
                    ))
                })?;
                info!(adapter_id = %self.adapter_id, action_type, "QQ platform action succeeded");
                Ok(ActionResult {
                    message_id: None,
                    raw,
                })
            }
            Err(error) => {
                warn!(adapter_id = %self.adapter_id, action_type, error = %error, "QQ platform action failed");
                Err(map_action_error(&error))
            }
        }
    }

    fn complete_message_action(
        &self,
        action_type: &'static str,
        message_scope: &'static str,
        result: Result<MessageResponse, ApiError>,
        message_log: Option<MessageActionLog>,
    ) -> Result<ActionResult, AdapterError> {
        match result {
            Ok(result) => {
                info!(
                    adapter_id = %self.adapter_id,
                    action_type = %action_type,
                    message_scope = %message_scope,
                    "QQ message action succeeded"
                );
                if let Some(message) = message_log {
                    info!(
                        target: MESSAGE_LOG_TARGET,
                        adapter_id = %self.adapter_id,
                        action_type = %action_type,
                        message_scope = %message_scope,
                        direction = "outbound",
                        status = "succeeded",
                        message_id = %result.id.as_deref().unwrap_or("-"),
                        target_id = %message.target_id,
                        content = message.content,
                        "sent QQ message content"
                    );
                }
                debug!(
                    adapter_id = %self.adapter_id,
                    action_type = %action_type,
                    message_id = %compact_id(result.id.as_deref().unwrap_or("-")),
                    "QQ message action result details"
                );
                Ok(ActionResult {
                    message_id: result.id.clone(),
                    raw: serde_json::to_value(result).unwrap_or(Value::Null),
                })
            }
            Err(error) => {
                warn!(
                    adapter_id = %self.adapter_id,
                    action_type = %action_type,
                    message_scope = %message_scope,
                    error = %error,
                    "QQ message action failed"
                );
                if let Some(message) = message_log {
                    info!(
                        target: MESSAGE_LOG_TARGET,
                        adapter_id = %self.adapter_id,
                        action_type = %action_type,
                        message_scope = %message_scope,
                        direction = "outbound",
                        status = "failed",
                        target_id = %message.target_id,
                        content = message.content,
                        error = %error,
                        "failed to send QQ message content"
                    );
                }
                Err(map_action_error(&error))
            }
        }
    }
}

fn decode_platform_payload<T>(name: &str, payload: Value) -> Result<T, AdapterError>
where
    T: for<'de> Deserialize<'de>,
{
    serde_json::from_value(payload)
        .map_err(|error| AdapterError::Action(format!("invalid {name} payload: {error}")))
}

fn require_object(name: &str, field: &str, value: &Value) -> Result<(), AdapterError> {
    value.is_object().then_some(()).ok_or_else(|| {
        AdapterError::Action(format!(
            "invalid {name} payload: {field} must be a JSON object"
        ))
    })
}

fn is_channel_content_action(name: &str) -> bool {
    matches!(
        name,
        "qq.guild.announce.create"
            | "qq.guild.announce.delete"
            | "qq.guild.announce.clear"
            | "qq.channel.pin.add"
            | "qq.channel.pin.delete"
            | "qq.channel.pin.clear"
            | "qq.channel.pin.list"
            | "qq.channel.schedule.list"
            | "qq.channel.schedule.get"
            | "qq.channel.schedule.create"
            | "qq.channel.schedule.update"
            | "qq.channel.schedule.delete"
    )
}

fn is_audio_forum_action(name: &str) -> bool {
    matches!(
        name,
        "qq.channel.audio.control"
            | "qq.channel.mic.join"
            | "qq.channel.mic.leave"
            | "qq.channel.thread.list"
            | "qq.channel.thread.get"
            | "qq.channel.thread.create"
            | "qq.channel.thread.delete"
    )
}

fn is_stream_upload_action(name: &str) -> bool {
    matches!(
        name,
        "qq.c2c.stream-message.send"
            | "qq.c2c.upload.prepare"
            | "qq.group.upload.prepare"
            | "qq.c2c.upload.part-finish"
            | "qq.group.upload.part-finish"
    )
}

fn reject_stream_upload_action_fields(name: &str, payload: &Value) -> Result<(), AdapterError> {
    let allowed = match name {
        "qq.c2c.stream-message.send" => &[
            "user_openid",
            "input_mode",
            "input_state",
            "index",
            "content_type",
            "content_raw",
            "event_id",
            "msg_id",
            "stream_msg_id",
            "msg_seq",
            "is_wakeup",
        ][..],
        "qq.c2c.upload.prepare" => &[
            "user_openid",
            "file_type",
            "file_size",
            "file_name",
            "md5",
            "sha1",
            "md5_10m",
        ],
        "qq.group.upload.prepare" => &[
            "group_openid",
            "file_type",
            "file_size",
            "file_name",
            "md5",
            "sha1",
            "md5_10m",
        ],
        "qq.c2c.upload.part-finish" => &[
            "user_openid",
            "upload_id",
            "part_index",
            "block_size",
            "md5",
        ],
        "qq.group.upload.part-finish" => &[
            "group_openid",
            "upload_id",
            "part_index",
            "block_size",
            "md5",
        ],
        _ => unreachable!("stream/upload Action field checker only calls known names"),
    };
    reject_unknown_object_fields(name, "payload", payload, allowed)
}

fn reject_audio_forum_action_fields(name: &str, payload: &Value) -> Result<(), AdapterError> {
    let allowed = match name {
        "qq.channel.audio.control" => &["channel_id", "audio_url", "text", "status"][..],
        "qq.channel.mic.join" | "qq.channel.mic.leave" | "qq.channel.thread.list" => {
            &["channel_id"]
        }
        "qq.channel.thread.get" | "qq.channel.thread.delete" => &["channel_id", "thread_id"],
        "qq.channel.thread.create" => &["channel_id", "title", "content", "format"],
        _ => unreachable!("audio/forum Action field checker only calls known names"),
    };
    reject_unknown_object_fields(name, "payload", payload, allowed)
}

fn reject_channel_content_action_fields(name: &str, payload: &Value) -> Result<(), AdapterError> {
    let allowed = match name {
        "qq.guild.announce.create" => &[
            "guild_id",
            "message_id",
            "channel_id",
            "announces_type",
            "recommend_channels",
        ][..],
        "qq.guild.announce.delete" => &["guild_id", "message_id"],
        "qq.guild.announce.clear" => &["guild_id"],
        "qq.channel.pin.add" | "qq.channel.pin.delete" => &["channel_id", "message_id"],
        "qq.channel.pin.clear" | "qq.channel.pin.list" => &["channel_id"],
        "qq.channel.schedule.list" => &["channel_id", "since"],
        "qq.channel.schedule.get" | "qq.channel.schedule.delete" => &["channel_id", "schedule_id"],
        "qq.channel.schedule.create" => &["channel_id", "schedule"],
        "qq.channel.schedule.update" => &["channel_id", "schedule_id", "schedule"],
        _ => unreachable!("channel-content Action field checker only calls known names"),
    };
    reject_unknown_object_fields(name, "payload", payload, allowed)?;
    if name == "qq.guild.announce.create" {
        if let Some(channels) = payload.get("recommend_channels").and_then(Value::as_array) {
            for (index, channel) in channels.iter().enumerate() {
                reject_unknown_object_fields(
                    name,
                    &format!("recommend_channels[{index}]"),
                    channel,
                    &["channel_id", "introduce"],
                )?;
            }
        }
    }
    if let Some(schedule) = payload.get("schedule") {
        reject_unknown_object_fields(
            name,
            "schedule",
            schedule,
            &[
                "name",
                "description",
                "start_timestamp",
                "end_timestamp",
                "jump_channel_id",
                "remind_type",
            ],
        )?;
    }
    Ok(())
}

fn reject_unknown_action_fields(name: &str, payload: &Value) -> Result<(), AdapterError> {
    match name {
        "qq.bot.share-link.create" => {
            reject_unknown_object_fields(name, "payload", payload, &["callback_data"])
        }
        "qq.bot.menu.update" => {
            reject_unknown_object_fields(name, "payload", payload, &["menu"])?;
            let Some(menu) = payload.get("menu") else {
                return Ok(());
            };
            reject_unknown_object_fields(name, "menu", menu, &["items"])?;
            let Some(items) = menu.get("items").and_then(Value::as_array) else {
                return Ok(());
            };
            for (index, item) in items.iter().enumerate() {
                reject_unknown_object_fields(
                    name,
                    &format!("menu.items[{index}]"),
                    item,
                    &[
                        "name",
                        "type",
                        "sub_menu_items",
                        "send_message",
                        "link",
                        "switch",
                    ],
                )?;
                if let Some(switch) = item.get("switch") {
                    reject_unknown_object_fields(
                        name,
                        &format!("menu.items[{index}].switch"),
                        switch,
                        &["switch_id", "default"],
                    )?;
                }
                if let Some(sub_items) = item.get("sub_menu_items").and_then(Value::as_array) {
                    for (sub_index, sub_item) in sub_items.iter().enumerate() {
                        reject_unknown_object_fields(
                            name,
                            &format!("menu.items[{index}].sub_menu_items[{sub_index}]"),
                            sub_item,
                            &["name", "type", "send_message", "link"],
                        )?;
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn reject_unknown_object_fields(
    name: &str,
    path: &str,
    value: &Value,
    allowed: &[&str],
) -> Result<(), AdapterError> {
    let Some(object) = value.as_object() else {
        return Ok(());
    };
    if let Some(field) = object
        .keys()
        .find(|field| !allowed.contains(&field.as_str()))
    {
        return Err(AdapterError::Action(format!(
            "invalid {name} payload: unknown field `{field}` at {path}"
        )));
    }
    Ok(())
}

const fn message_scope_name(target: &MessageTarget) -> &'static str {
    match target {
        MessageTarget::Group { .. } => "group",
        MessageTarget::Private { .. } | MessageTarget::GuildDirect { .. } => "private",
        MessageTarget::Channel { .. } => "channel",
    }
}

fn image_file_type(attachment: &MediaAttachment) -> Result<MediaFileType, AdapterError> {
    attachment
        .validated_image_mime()
        .map(|_| MediaFileType::IMAGE)
        .ok_or_else(|| {
            AdapterError::Action(format!(
                "QQ inline media has an unsupported MIME type or mismatched image signature: `{}`",
                attachment.mime_type()
            ))
        })
}

pub(crate) fn compact_id(value: &str) -> String {
    const EDGE_LENGTH: usize = 8;
    let characters = value.chars().collect::<Vec<_>>();
    if characters.len() <= EDGE_LENGTH * 2 {
        return value.to_owned();
    }
    let prefix = characters[..EDGE_LENGTH].iter().collect::<String>();
    let suffix = characters[characters.len() - EDGE_LENGTH..]
        .iter()
        .collect::<String>();
    format!("{prefix}…{suffix}")
}

#[derive(Debug)]
struct MessageLog {
    message_id: String,
    sender_id: String,
    target_id: String,
    content: String,
}

#[derive(Debug)]
struct MessageActionLog {
    target_id: String,
    content: String,
}

impl MessageActionLog {
    fn new(target: &MessageTarget, content: String) -> Self {
        let target_id = match target {
            MessageTarget::Group { group_id } => group_id.clone(),
            MessageTarget::Private { user_id } => user_id.clone(),
            MessageTarget::Channel { channel_id } => channel_id.clone(),
            MessageTarget::GuildDirect { guild_id } => guild_id.clone(),
        };
        Self { target_id, content }
    }
}

impl From<&bot_core::CommonMessage> for MessageLog {
    fn from(message: &bot_core::CommonMessage) -> Self {
        let target_id = match &message.target {
            MessageTarget::Group { group_id } => group_id.clone(),
            MessageTarget::Private { user_id } => user_id.clone(),
            MessageTarget::Channel { channel_id } => channel_id.clone(),
            MessageTarget::GuildDirect { guild_id } => guild_id.clone(),
        };
        Self {
            message_id: message.message_id.clone(),
            sender_id: message.sender.id.clone(),
            target_id,
            content: message.text.clone(),
        }
    }
}

fn map_action_error(error: &ApiError) -> AdapterError {
    match error {
        ApiError::Request(source) => {
            let diagnostic = if source.is_timeout() {
                "request timed out"
            } else if source.is_decode() {
                "response decoding failed"
            } else if source.is_body() {
                "body transport failed"
            } else if source.is_connect() {
                "connection transport failed"
            } else {
                "request transport failed"
            };
            AdapterError::ActionUnknown(format!("{error}: {diagnostic}"))
        }
        ApiError::Dns(_)
        | ApiError::DnsTimeout
        | ApiError::DnsNoAddresses
        | ApiError::UploadTimeout
        | ApiError::Decode(_)
        | ApiError::PanelDecode { .. }
        | ApiError::ResponseTooLarge
        | ApiError::InvalidGuildResourceResponse(_)
        | ApiError::InvalidForumResponse(_)
        | ApiError::InvalidStreamUploadResponse(_) => {
            AdapterError::ActionUnknown(error.to_string())
        }
        ApiError::Authentication(_)
        | ApiError::HttpStatus { .. }
        | ApiError::Platform { .. }
        | ApiError::InvalidChannelPermissionRequest(_)
        | ApiError::InvalidGuildControlRequest(_)
        | ApiError::InvalidGuildRequest(_)
        | ApiError::InvalidGuildResourceRequest(_)
        | ApiError::InvalidMenuRequest(_)
        | ApiError::InvalidPanelRequest(_)
        | ApiError::InvalidChannelContentRequest(_)
        | ApiError::InvalidAudioRequest(_)
        | ApiError::InvalidForumRequest(_)
        | ApiError::InvalidStreamUploadRequest(_)
        | ApiError::InvalidInteractionRequest(_)
        | ApiError::InvalidReactionRequest(_)
        | ApiError::InvalidShareLinkRequest(_)
        | ApiError::InvalidMediaUploadRequest(_)
        | ApiError::InvalidRequest(_)
        | ApiError::InvalidUrl(_) => AdapterError::Action(error.to_string()),
    }
}

#[async_trait]
impl Adapter for QqWebSocketAdapter {
    fn id(&self) -> &AdapterId {
        &self.config.adapter_id
    }

    fn platform(&self) -> &'static str {
        "qq.official"
    }

    async fn run(&self, events: EventSender, shutdown: ShutdownSignal) -> Result<(), AdapterError> {
        self.run_forever(events, shutdown).await
    }

    async fn execute(&self, action: Action) -> Result<ActionResult, AdapterError> {
        self.actions.execute_action(action).await
    }

    async fn event_handled(&self, event: &EventEnvelope) -> Result<(), AdapterError> {
        if let Some(delivery_id) = event.delivery_id {
            self.session.lock().await.mark_handled(delivery_id);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionExit {
    Shutdown,
    Reconnect,
}

#[derive(Debug, thiserror::Error)]
enum ConnectionError {
    #[error(transparent)]
    Api(#[from] qqbot_protocol::ApiError),
    #[error(transparent)]
    WebSocket(#[from] tungstenite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Mapping(#[from] MappingError),
    #[error("QQ Gateway did not send Hello before timeout")]
    HelloTimeout,
    #[error("QQ Gateway connection attempt timed out")]
    ConnectTimeout,
    #[error("invalid QQ Gateway URL: {0}")]
    InvalidGatewayUrl(String),
    #[error("QQ Gateway closed before Hello")]
    ClosedBeforeHello,
    #[error("expected QQ Gateway opcode {expected:?}, received {actual:?}")]
    UnexpectedOpcode { expected: OpCode, actual: OpCode },
    #[error("QQ Gateway Hello has a missing or zero heartbeat_interval")]
    InvalidHeartbeatInterval,
    #[error("QQ Gateway Ready is missing session_id")]
    MissingSessionId,
    #[error("QQ Gateway heartbeat ACK was not received")]
    HeartbeatAckMissing,
    #[error("QQ Gateway connection closed")]
    ConnectionClosed,
    #[error("runtime event queue is closed")]
    EventQueueClosed,
    #[error("runtime event queue is full; reconnecting so the event can be replayed")]
    EventQueueBackpressure,
    #[error("event Adapter mismatch: expected `{expected}`, received `{actual}`")]
    EventAdapterMismatch {
        expected: AdapterId,
        actual: AdapterId,
    },
    #[error("too many QQ Gateway events are awaiting successful handler completion")]
    UncommittedEventLimit,
    #[error("QQ Gateway dispatch sequence decreased from {last} to {received}")]
    InvalidDispatchSequence { last: u64, received: u64 },
    #[error("QQ Gateway closed with non-retryable code {code}: {reason}")]
    FatalClose { code: u16, reason: String },
}

fn validate_gateway_url(value: &str) -> Result<(), ConnectionError> {
    let url = url::Url::parse(value)
        .map_err(|error| ConnectionError::InvalidGatewayUrl(error.to_string()))?;
    let loopback = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    if url.scheme() != "wss" && !(url.scheme() == "ws" && loopback) {
        return Err(ConnectionError::InvalidGatewayUrl(
            "URL must use wss".to_owned(),
        ));
    }
    let trusted_qq_host = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("qq.com")
            || host.ends_with(".qq.com")
            || host.eq_ignore_ascii_case("sgroup.qq.com")
            || host.ends_with(".sgroup.qq.com")
    });
    if !loopback && !trusted_qq_host {
        return Err(ConnectionError::InvalidGatewayUrl(
            "host is not an approved QQ Gateway domain".to_owned(),
        ));
    }
    Ok(())
}

impl ConnectionError {
    fn is_fatal(&self) -> bool {
        match self {
            Self::FatalClose { .. }
            | Self::InvalidGatewayUrl(_)
            | Self::EventAdapterMismatch { .. } => true,
            Self::Api(error) => is_fatal_api_error(error),
            _ => false,
        }
    }
}

#[derive(Debug, Default)]
struct ReconnectBackoff {
    attempt: u32,
}

impl ReconnectBackoff {
    fn connected(&mut self) {
        self.attempt = 0;
    }

    fn next_delay(&mut self, minimum: Duration, maximum: Duration) -> Duration {
        let delay = reconnect_delay(minimum, maximum, self.attempt);
        self.attempt = self.attempt.saturating_add(1);
        delay
    }
}

#[derive(Debug, Default)]
struct SessionState {
    session_id: Option<String>,
    last_received: Option<u64>,
    last_committed: Option<u64>,
    pending: VecDeque<PendingDispatch>,
    next_delivery_id: u64,
}

impl SessionState {
    fn prepare_connection(&mut self) -> Option<ResumeState> {
        Some(ResumeState {
            session_id: self.session_id.clone()?,
            seq: self.last_committed?,
        })
    }

    fn record_dispatch(
        &mut self,
        seq: u64,
        has_event: bool,
    ) -> Result<DispatchRecord, ConnectionError> {
        if self
            .last_committed
            .is_some_and(|committed| seq <= committed)
            || self.pending.iter().any(|dispatch| dispatch.seq == seq)
        {
            return Ok(DispatchRecord::Duplicate);
        }
        if let Some(last) = self.last_received {
            if seq < last {
                return Err(ConnectionError::InvalidDispatchSequence {
                    last,
                    received: seq,
                });
            }
        }
        if has_event && self.pending.len() >= MAX_PENDING_DISPATCHES {
            return Err(ConnectionError::UncommittedEventLimit);
        }
        let delivery_id = has_event.then(|| {
            self.next_delivery_id = self.next_delivery_id.wrapping_add(1).max(1);
            self.next_delivery_id
        });
        self.last_received = Some(seq);
        self.pending.push_back(PendingDispatch {
            seq,
            completed: !has_event,
            delivery_id,
        });
        self.advance_committed();
        Ok(DispatchRecord::Accepted(delivery_id))
    }

    fn mark_handled(&mut self, delivery_id: u64) {
        if let Some(dispatch) = self
            .pending
            .iter_mut()
            .find(|dispatch| dispatch.delivery_id == Some(delivery_id))
        {
            dispatch.completed = true;
        }
        self.advance_committed();
    }

    fn rollback_dispatch(&mut self, seq: u64) {
        self.pending.retain(|dispatch| dispatch.seq != seq);
        self.last_received = self
            .pending
            .back()
            .map(|dispatch| dispatch.seq)
            .or(self.last_committed);
    }

    fn advance_committed(&mut self) {
        while self.pending.front().is_some_and(|item| item.completed) {
            if let Some(item) = self.pending.pop_front() {
                self.last_committed = Some(item.seq);
            }
        }
    }

    fn clear(&mut self) {
        let next_delivery_id = self.next_delivery_id;
        *self = Self {
            next_delivery_id,
            ..Self::default()
        };
    }
}

#[derive(Debug)]
struct PendingDispatch {
    seq: u64,
    delivery_id: Option<u64>,
    completed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchRecord {
    Accepted(Option<u64>),
    Duplicate,
}

#[derive(Debug)]
struct ResumeState {
    session_id: String,
    seq: u64,
}

#[derive(Serialize)]
struct OutboundPayload<T> {
    op: OpCode,
    d: T,
}

#[derive(Serialize)]
struct IdentifyData<'a> {
    token: String,
    intents: Intents,
    shard: [u32; 2],
    properties: BTreeMap<&'a str, &'a str>,
}

#[derive(Serialize)]
struct ResumeData {
    token: String,
    session_id: String,
    seq: u64,
}

async fn send_json<S, T>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    value: &T,
) -> Result<(), ConnectionError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    T: Serialize,
{
    let text = serde_json::to_string(value)?;
    socket.send(Message::Text(text.into())).await?;
    Ok(())
}

fn decode_message(message: Message) -> Result<GatewayPayload, ConnectionError> {
    match message {
        Message::Text(text) => Ok(serde_json::from_str(text.as_str())?),
        Message::Binary(bytes) => Ok(serde_json::from_slice(&bytes)?),
        _ => Err(ConnectionError::ClosedBeforeHello),
    }
}

fn is_fatal_close_code(code: u16) -> bool {
    matches!(
        code,
        4001 | 4002 | 4003 | 4004 | 4005 | 4010 | 4011 | 4012 | 4013 | 4014 | 4914 | 4915
    )
}

fn is_fatal_api_error(error: &ApiError) -> bool {
    match error {
        ApiError::InvalidUrl(_)
        | ApiError::InvalidRequest(_)
        | ApiError::InvalidMediaUploadRequest(_)
        | ApiError::InvalidChannelPermissionRequest(_)
        | ApiError::InvalidGuildControlRequest(_)
        | ApiError::InvalidGuildRequest(_)
        | ApiError::InvalidGuildResourceRequest(_)
        | ApiError::InvalidMenuRequest(_)
        | ApiError::InvalidPanelRequest(_)
        | ApiError::InvalidChannelContentRequest(_)
        | ApiError::InvalidAudioRequest(_)
        | ApiError::InvalidForumRequest(_)
        | ApiError::InvalidStreamUploadRequest(_)
        | ApiError::InvalidInteractionRequest(_)
        | ApiError::InvalidReactionRequest(_)
        | ApiError::InvalidShareLinkRequest(_) => true,
        ApiError::Authentication(AuthError::HttpStatus { status })
        | ApiError::HttpStatus { status, .. } => status.is_client_error() && status.as_u16() != 429,
        ApiError::Authentication(AuthError::Request(_) | AuthError::InvalidResponse(_))
        | ApiError::Request(_)
        | ApiError::Dns(_)
        | ApiError::DnsTimeout
        | ApiError::DnsNoAddresses
        | ApiError::UploadTimeout
        | ApiError::Platform { .. }
        | ApiError::ResponseTooLarge
        | ApiError::Decode(_)
        | ApiError::PanelDecode { .. }
        | ApiError::InvalidGuildResourceResponse(_)
        | ApiError::InvalidForumResponse(_)
        | ApiError::InvalidStreamUploadResponse(_) => false,
    }
}

fn reconnect_delay(minimum: Duration, maximum: Duration, attempt: u32) -> Duration {
    let exponent = attempt.min(10);
    let multiplier = 1_u32 << exponent;
    let base = minimum.saturating_mul(multiplier).min(maximum);
    let jitter_millis = (u64::from(attempt).wrapping_mul(1_103_515_245) + 12_345) % 251;
    base.saturating_add(Duration::from_millis(jitter_millis))
        .min(maximum)
}

#[cfg(test)]
mod tests {
    use bot_core::MediaAttachment;
    use qqbot_protocol::{ApiError, AuthError, MediaFileType};
    use serde_json::json;

    use super::{
        DispatchRecord, ReconnectBackoff, SessionState, image_file_type, is_fatal_api_error,
        require_object,
    };

    #[test]
    fn platform_document_fields_require_json_objects() {
        require_object("qq.message.markdown", "body", &json!({"content":"ok"})).unwrap();
        assert!(require_object("qq.message.markdown", "body", &json!(null)).is_err());
        assert!(require_object("qq.channel.create", "body", &json!(["invalid"])).is_err());
        assert!(require_object("qq.message.markdown", "keyboard", &json!("bad")).is_err());
    }

    #[test]
    fn common_media_accepts_only_bytes_matching_a_supported_image_mime() {
        let png = MediaAttachment::image(
            "Image/PNG; charset=binary",
            None,
            b"\x89PNG\r\n\x1a\n".to_vec(),
        )
        .unwrap();
        assert_eq!(image_file_type(&png).unwrap(), MediaFileType::IMAGE);

        assert!(MediaAttachment::image("video/mp4", None, b"video".to_vec()).is_err());
        assert!(MediaAttachment::image("image/png", None, b"not an image".to_vec()).is_err());
    }

    #[test]
    fn committed_sequence_only_advances_across_contiguous_completed_events() {
        let mut state = SessionState::default();
        state.record_dispatch(1, false).unwrap();
        let DispatchRecord::Accepted(Some(first_delivery)) =
            state.record_dispatch(2, true).unwrap()
        else {
            panic!("first event must be accepted")
        };
        let DispatchRecord::Accepted(Some(second_delivery)) =
            state.record_dispatch(3, true).unwrap()
        else {
            panic!("second event must be accepted")
        };

        state.mark_handled(second_delivery);
        assert_eq!(state.last_committed, Some(1));
        state.mark_handled(first_delivery);
        assert_eq!(state.last_committed, Some(3));
    }

    #[test]
    fn acknowledgement_cannot_complete_a_replayed_delivery() {
        let mut state = SessionState {
            session_id: Some("session".to_owned()),
            last_committed: Some(1),
            ..SessionState::default()
        };
        let DispatchRecord::Accepted(Some(old_delivery)) = state.record_dispatch(2, true).unwrap()
        else {
            panic!("original event must be accepted")
        };
        state.prepare_connection();
        assert_eq!(
            state.record_dispatch(2, true).unwrap(),
            DispatchRecord::Duplicate
        );

        state.mark_handled(old_delivery);
        assert_eq!(state.last_committed, Some(2));
    }

    #[test]
    fn failed_queue_admission_allows_gateway_replay() {
        let mut state = SessionState {
            session_id: Some("session".to_owned()),
            last_committed: Some(1),
            ..SessionState::default()
        };
        let DispatchRecord::Accepted(Some(first_delivery)) =
            state.record_dispatch(2, true).unwrap()
        else {
            panic!("original event must be accepted")
        };
        state.rollback_dispatch(2);

        let DispatchRecord::Accepted(Some(replayed_delivery)) =
            state.record_dispatch(2, true).unwrap()
        else {
            panic!("replayed event must be accepted after rollback")
        };
        assert_ne!(first_delivery, replayed_delivery);
    }

    #[test]
    fn authenticated_connection_resets_exponential_backoff() {
        let minimum = std::time::Duration::from_secs(1);
        let maximum = std::time::Duration::from_secs(30);
        let mut backoff = ReconnectBackoff::default();
        let first = backoff.next_delay(minimum, maximum);
        assert!(backoff.next_delay(minimum, maximum) > first);
        backoff.connected();
        assert_eq!(backoff.next_delay(minimum, maximum), first);
    }

    #[test]
    fn deterministic_client_auth_errors_are_fatal_but_rate_limits_are_retryable() {
        assert!(is_fatal_api_error(&ApiError::Authentication(
            AuthError::HttpStatus {
                status: reqwest::StatusCode::UNAUTHORIZED,
            },
        )));
        assert!(!is_fatal_api_error(&ApiError::HttpStatus {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            code: None,
            message: None,
            trace_id: None,
            retry_after: Some(std::time::Duration::from_secs(1)),
        }));
    }
}
