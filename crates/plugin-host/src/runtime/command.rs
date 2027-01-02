//! Host command execution and action-completion mapping.

use super::{
    Action, ActionCompleted, ActionStatus, Adapter, AdapterError, Arc, AssetDigest, AssetStore,
    BTreeMap, BTreeSet, BrowserExecutionError, BrowserExecutor, BrowserRun, BrowserStep,
    ContextError, ExecutionOrigin, HttpExecutionError, HttpExecutor, HttpRequest, MediaReply,
    MediaSend, PluginCommand, PluginError, PluginManifest, SendMessageAction, TrustedPlatformQuery,
    Value,
};
use bot_core::{MediaAttachment, ReplyMediaAction, SendMediaAction, execute_traced_action};
use plugin_api::{PluginMessageTarget, url_path_matches_prefix};
use reqwest::header::{HeaderName, HeaderValue};

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) async fn execute_context_command(
    origin: ExecutionOrigin<'_>,
    source_event_id: &str,
    command: &PluginCommand,
    http_executor: &dyn HttpExecutor,
    browser_executor: &dyn BrowserExecutor,
    assets: &AssetStore,
    instance_id: &str,
    manifest: &PluginManifest,
    granted_capabilities: &BTreeSet<String>,
    trusted_platform_queries: &BTreeSet<TrustedPlatformQuery>,
    adapters: &BTreeMap<String, Arc<dyn Adapter>>,
    validated_image: Option<super::media::ValidatedImage>,
) -> Result<Value, PluginError> {
    if let Some(query) = trusted_platform_queries
        .iter()
        .find(|query| query.action_name() == command.kind)
    {
        let action = Action::Platform {
            name: command.kind.clone(),
            payload: command.payload.clone(),
        };
        let result = match origin {
            ExecutionOrigin::Event(context) => {
                if context.platform() != query.platform() {
                    return Err(PluginError::Permanent(format!(
                        "trusted platform query `{}` requires platform `{}`",
                        query.action_name(),
                        query.platform()
                    )));
                }
                context
                    .execute(action)
                    .await
                    .map_err(|error| context_command_error(&error))?
            }
            ExecutionOrigin::Recovered(origin) => {
                let persisted_platform = origin.platform.as_deref().ok_or_else(|| {
                    PluginError::PermissionDenied(
                        "recovered trusted platform query lacks an original platform binding"
                            .to_owned(),
                    )
                })?;
                let adapter = adapters.get(&origin.adapter_id).ok_or_else(|| {
                    PluginError::Permanent(format!(
                        "recovered event adapter `{}` is unavailable",
                        origin.adapter_id
                    ))
                })?;
                if persisted_platform != query.platform()
                    || adapter.platform() != persisted_platform
                {
                    return Err(PluginError::Permanent(format!(
                        "trusted platform query `{}` requires platform `{}`",
                        query.action_name(),
                        query.platform()
                    )));
                }
                execute_traced_action(adapter.as_ref(), source_event_id, action)
                    .await
                    .map_err(|error| adapter_command_error(&error))?
            }
            ExecutionOrigin::Scheduled { .. } => {
                return Err(PluginError::Permanent(
                    "trusted platform queries are unavailable for scheduled events".to_owned(),
                ));
            }
        };
        return serde_json::to_value(result)
            .map_err(|error| PluginError::Permanent(error.to_string()));
    }
    match command.kind.as_str() {
        "message.reply" => {
            let message_text = command
                .payload
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    PluginError::Permanent("message.reply requires content".to_owned())
                })?;
            let result = match origin {
                ExecutionOrigin::Event(context) => context
                    .reply_with_event_id(source_event_id, message_text)
                    .await
                    .map_err(|error| context_command_error(&error))?,
                ExecutionOrigin::Recovered(origin) => {
                    let target = origin.reply_target.clone().ok_or_else(|| {
                        PluginError::Permanent(
                            "recovered event does not provide a reply target".to_owned(),
                        )
                    })?;
                    let source_message_id = origin.source_message_id.clone().ok_or_else(|| {
                        PluginError::Permanent(
                            "recovered event does not provide a source message ID".to_owned(),
                        )
                    })?;
                    let adapter = adapters.get(&origin.adapter_id).ok_or_else(|| {
                        PluginError::Permanent(format!(
                            "recovered event adapter `{}` is unavailable",
                            origin.adapter_id
                        ))
                    })?;
                    execute_traced_action(
                        adapter.as_ref(),
                        source_event_id,
                        Action::Reply(bot_core::ReplyAction {
                            target,
                            source_message_id,
                            content: message_text.to_owned(),
                        }),
                    )
                    .await
                    .map_err(|error| adapter_command_error(&error))?
                }
                ExecutionOrigin::Scheduled { .. } => {
                    return Err(PluginError::Permanent(
                        "message.reply is unavailable for scheduled events; use message.send"
                            .to_owned(),
                    ));
                }
            };
            serde_json::to_value(result).map_err(|error| PluginError::Permanent(error.to_string()))
        }
        "message.send" => {
            let action: SendMessageAction = serde_json::from_value(command.payload.clone())
                .map_err(|error| PluginError::Permanent(error.to_string()))?;
            let result = match origin {
                ExecutionOrigin::Event(context) => context
                    .execute_with_event_id(source_event_id, Action::SendMessage(action))
                    .await
                    .map_err(|error| context_command_error(&error))?,
                ExecutionOrigin::Scheduled { adapter_id } => execute_traced_action(
                    adapters
                        .get(adapter_id)
                        .ok_or_else(|| {
                            PluginError::Permanent(format!(
                                "scheduled event adapter `{adapter_id}` is unavailable"
                            ))
                        })?
                        .as_ref(),
                    source_event_id,
                    Action::SendMessage(action),
                )
                .await
                .map_err(|error| adapter_command_error(&error))?,
                ExecutionOrigin::Recovered(origin) => execute_traced_action(
                    adapters
                        .get(&origin.adapter_id)
                        .ok_or_else(|| {
                            PluginError::Permanent(format!(
                                "recovered event adapter `{}` is unavailable",
                                origin.adapter_id
                            ))
                        })?
                        .as_ref(),
                    source_event_id,
                    Action::SendMessage(action),
                )
                .await
                .map_err(|error| adapter_command_error(&error))?,
            };
            serde_json::to_value(result).map_err(|error| PluginError::Permanent(error.to_string()))
        }
        "http.download" | "http.upload" => {
            // At most 32 MiB of download bodies can be in flight across all instances.
            static DOWNLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
            if !manifest.permissions.actions.contains(&command.kind)
                || !granted_capabilities.contains(&command.kind)
                || !granted_capabilities.contains("http.request")
            {
                return Err(PluginError::PermissionDenied(format!(
                    "{} is not granted",
                    command.kind
                )));
            }
            let invalid = |_: serde_json::Error| {
                PluginError::Permanent("invalid HTTP transfer payload".into())
            };
            let download = command.kind == "http.download";
            let mut slot = None;
            let mut upload = None;
            let request = if download {
                let r: plugin_api::HttpDownload =
                    serde_json::from_value(command.payload.clone()).map_err(invalid)?;
                slot =
                    Some(DOWNLOADS.acquire().await.map_err(|_| {
                        PluginError::ResourceExhausted("download unavailable".into())
                    })?);
                assets
                    // The shortest valid MIME is three bytes. Recheck the exact cost after GET.
                    .preflight(instance_id, "a/b", &[])
                    .map_err(|e| PluginError::ResourceExhausted(e.to_string()))?;
                HttpRequest {
                    method: "GET".into(),
                    url: r.url,
                    headers: r.headers,
                    body: None,
                    timeout_ms: r.timeout_ms,
                    max_response_bytes: r.max_response_bytes,
                }
            } else {
                let r: plugin_api::HttpUpload =
                    serde_json::from_value(command.payload.clone()).map_err(invalid)?;
                let asset = assets
                    .get(instance_id, &r.asset_id)
                    .map_err(|e| PluginError::Permanent(e.to_string()))?;
                upload = Some(asset.data);
                let mut headers = r.headers;
                if !headers
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case("content-type"))
                {
                    headers.insert("content-type".into(), asset.mime_type);
                }
                HttpRequest {
                    method: "POST".into(),
                    url: r.url,
                    headers,
                    body: None,
                    timeout_ms: r.timeout_ms,
                    max_response_bytes: r.max_response_bytes,
                }
            };
            let response = http_executor
                .execute_transfer(
                    &manifest.permissions.http,
                    granted_capabilities,
                    request,
                    upload,
                )
                .await
                .map_err(http_plugin_error)?;
            if !download {
                return serde_json::to_value(response)
                    .map_err(|e| PluginError::Permanent(e.to_string()));
            }
            if !(200..300).contains(&response.status) {
                return Err(PluginError::Permanent(format!(
                    "HTTP download returned {}",
                    response.status
                )));
            }
            let mime = response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                .map(|(_, value)| value)
                .and_then(|v| v.split(';').next())
                .map(str::trim)
                .filter(|mime| crate::assets::validate_mime_type(mime).is_ok())
                .unwrap_or("application/octet-stream")
                .to_ascii_lowercase();
            let reference = store_artifact(assets, instance_id, mime, response.body, slot).await?;
            serde_json::to_value(reference).map_err(|e| PluginError::Permanent(e.to_string()))
        }
        "http.request" => {
            let request: HttpRequest = serde_json::from_value(command.payload.clone())
                .map_err(|error| PluginError::Permanent(error.to_string()))?;
            let response = http_executor
                .execute(&manifest.permissions.http, granted_capabilities, &request)
                .await
                .map_err(http_plugin_error)?;
            serde_json::to_value(response)
                .map_err(|error| PluginError::Permanent(error.to_string()))
        }
        "browser.run" => {
            let request: BrowserRun = serde_json::from_value(command.payload.clone())
                .map_err(|error| PluginError::Permanent(error.to_string()))?;
            validate_browser_request(manifest, granted_capabilities, &request)?;
            let execution = browser_executor
                .execute(
                    &manifest.permissions.browser,
                    granted_capabilities,
                    &request,
                )
                .await
                .map_err(browser_plugin_error)?;
            store_browser_execution(assets, instance_id, execution).await
        }
        "media.create" => {
            if !manifest.permissions.actions.contains("media.create")
                || !granted_capabilities.contains("media.create")
            {
                return Err(PluginError::PermissionDenied(
                    "media.create is not granted".to_owned(),
                ));
            }
            // Only reuse an invocation-local receipt for this exact persisted payload.
            let data = match validated_image.filter(|image| image.payload == command.payload) {
                Some(image) => image.data,
                None => super::media::decode_create_async(command.payload.clone()).await?,
            };
            let request: plugin_api::MediaCreate = serde_json::from_value(command.payload.clone())
                .map_err(|_| PluginError::Permanent("invalid media.create payload".to_owned()))?;
            let reference = assets
                .insert(instance_id, request.mime_type, data)
                .map_err(|error| PluginError::ResourceExhausted(error.to_string()))?;
            serde_json::to_value(reference)
                .map_err(|error| PluginError::Permanent(error.to_string()))
        }
        "media.reply" => {
            let request: MediaReply = serde_json::from_value(command.payload.clone())
                .map_err(|error| PluginError::Permanent(error.to_string()))?;
            let asset = assets
                .get_media(instance_id, &request.asset_id)
                .map_err(|error| PluginError::Permanent(error.to_string()))?;
            let result = match origin {
                ExecutionOrigin::Event(context) => context
                    .execute_with_event_id(
                        source_event_id,
                        Action::ReplyMedia(ReplyMediaAction {
                            target: context.reply_target().cloned().ok_or_else(|| {
                                PluginError::Permanent(
                                    "event does not provide a reply target".to_owned(),
                                )
                            })?,
                            source_message_id: context
                                .source_message_id()
                                .map(str::to_owned)
                                .ok_or_else(|| {
                                    PluginError::Permanent(
                                        "event does not provide a source message ID".to_owned(),
                                    )
                                })?,
                            attachment: MediaAttachment::image(
                                asset.mime_type,
                                None,
                                asset.data.to_vec(),
                            )
                            .map_err(|error| PluginError::Permanent(error.to_owned()))?,
                            caption: request.caption,
                        }),
                    )
                    .await
                    .map_err(|error| context_command_error(&error))?,
                ExecutionOrigin::Recovered(origin) => {
                    let target = origin.reply_target.clone().ok_or_else(|| {
                        PluginError::Permanent(
                            "recovered event does not provide a reply target".to_owned(),
                        )
                    })?;
                    let source_message_id = origin.source_message_id.clone().ok_or_else(|| {
                        PluginError::Permanent(
                            "recovered event does not provide a source message ID".to_owned(),
                        )
                    })?;
                    let adapter = adapters.get(&origin.adapter_id).ok_or_else(|| {
                        PluginError::Permanent(format!(
                            "recovered event adapter `{}` is unavailable",
                            origin.adapter_id
                        ))
                    })?;
                    execute_traced_action(
                        adapter.as_ref(),
                        source_event_id,
                        Action::ReplyMedia(ReplyMediaAction {
                            target,
                            source_message_id,
                            attachment: MediaAttachment::image(
                                asset.mime_type,
                                None,
                                asset.data.to_vec(),
                            )
                            .map_err(|error| PluginError::Permanent(error.to_owned()))?,
                            caption: request.caption,
                        }),
                    )
                    .await
                    .map_err(|error| adapter_command_error(&error))?
                }
                ExecutionOrigin::Scheduled { .. } => {
                    return Err(PluginError::Permanent(
                        "media.reply is unavailable for scheduled events; use media.send"
                            .to_owned(),
                    ));
                }
            };
            if request.consume {
                assets
                    .remove(instance_id, &request.asset_id)
                    .map_err(|error| PluginError::Permanent(error.to_string()))?;
            }
            serde_json::to_value(result).map_err(|error| PluginError::Permanent(error.to_string()))
        }
        "media.send" => {
            let request: MediaSend = serde_json::from_value(command.payload.clone())
                .map_err(|error| PluginError::Permanent(error.to_string()))?;
            let asset = assets
                .get_media(instance_id, &request.asset_id)
                .map_err(|error| PluginError::Permanent(error.to_string()))?;
            let adapter_id = match origin {
                ExecutionOrigin::Event(context) => context.adapter_id().to_string(),
                ExecutionOrigin::Recovered(origin) => origin.adapter_id.clone(),
                ExecutionOrigin::Scheduled { adapter_id } => adapter_id.to_owned(),
            };
            let adapter = adapters.get(&adapter_id).ok_or_else(|| {
                PluginError::Permanent(format!("adapter `{adapter_id}` is unavailable"))
            })?;
            let result = execute_traced_action(
                adapter.as_ref(),
                source_event_id,
                Action::SendMedia(SendMediaAction {
                    target: message_target(request.target),
                    attachment: MediaAttachment::image(asset.mime_type, None, asset.data.to_vec())
                        .map_err(|error| PluginError::Permanent(error.to_owned()))?,
                    caption: request.caption,
                }),
            )
            .await
            .map_err(|error| adapter_command_error(&error))?;
            if request.consume {
                assets
                    .remove(instance_id, &request.asset_id)
                    .map_err(|error| PluginError::Permanent(error.to_string()))?;
            }
            serde_json::to_value(result).map_err(|error| PluginError::Permanent(error.to_string()))
        }
        other => Err(PluginError::Permanent(format!(
            "command executor `{other}` is not implemented"
        ))),
    }
}

async fn store_artifact(
    assets: &AssetStore,
    instance_id: &str,
    mime_type: String,
    data: Vec<u8>,
    slot: Option<tokio::sync::SemaphorePermit<'static>>,
) -> Result<plugin_api::AssetReference, PluginError> {
    assets
        .preflight(instance_id, &mime_type, &data)
        .map_err(|error| PluginError::ResourceExhausted(error.to_string()))?;
    let (data, digest, slot) = tokio::task::spawn_blocking(move || {
        let digest = AssetDigest::from_data(&data);
        (data, digest, slot)
    })
    .await
    .map_err(|error| PluginError::Permanent(format!("asset hashing task failed: {error}")))?;
    assets
        .insert_prehashed(instance_id, mime_type, data, digest, slot.is_some())
        .map_err(|e| PluginError::ResourceExhausted(e.to_string()))
}

async fn store_browser_execution(
    assets: &AssetStore,
    instance_id: &str,
    execution: crate::BrowserExecution,
) -> Result<Value, PluginError> {
    let (final_url, title, extracted_text, artifacts) = execution.into_parts();
    let mut references = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        let (mime_type, data) = artifact.into_parts();
        references.push(store_artifact(assets, instance_id, mime_type, data, None).await?);
    }
    serde_json::to_value(plugin_api::BrowserRunResult {
        final_url,
        title,
        extracted_text,
        assets: references,
    })
    .map_err(|error| PluginError::Permanent(error.to_string()))
}

#[allow(clippy::too_many_lines)]
fn validate_browser_request(
    manifest: &PluginManifest,
    grants: &BTreeSet<String>,
    request: &BrowserRun,
) -> Result<(), PluginError> {
    if request.steps.is_empty() || request.steps.len() > 32 {
        return Err(PluginError::Permanent(
            "browser.run requires between 1 and 32 steps".to_owned(),
        ));
    }
    if request.viewport.width < 320
        || request.viewport.width > 3840
        || request.viewport.height < 240
        || request.viewport.height > 2160
        || !(1..=3).contains(&request.viewport.device_scale_factor)
    {
        return Err(PluginError::Permanent(
            "browser viewport exceeds Host limits".to_owned(),
        ));
    }
    if request
        .user_agent
        .as_ref()
        .is_some_and(|value| value.len() > 1024)
        || request
            .locale
            .as_ref()
            .is_some_and(|value| value.is_empty() || value.len() > 64)
        || request
            .timezone
            .as_ref()
            .is_some_and(|value| value.is_empty() || value.len() > 128)
    {
        return Err(PluginError::Permanent(
            "browser user-agent, locale, or timezone exceeds Host limits".to_owned(),
        ));
    }
    let mut normalized_header_names = BTreeSet::new();
    if request.extra_headers.len() > 32
        || request.extra_headers.iter().any(|(name, value)| {
            let normalized = name.to_ascii_lowercase();
            name.is_empty()
                || name.len() > 128
                || value.len() > 4096
                || HeaderName::from_bytes(name.as_bytes()).is_err()
                || HeaderValue::from_bytes(value.as_bytes()).is_err()
                || !normalized_header_names.insert(normalized.clone())
                || matches!(
                    normalized.as_str(),
                    "authorization" | "cookie" | "host" | "proxy-authorization"
                )
        })
    {
        return Err(PluginError::Permanent(
            "browser headers exceed limits or contain a forbidden name".to_owned(),
        ));
    }
    let mut current_url = None;
    let mut fixed_wait_ms = 0_u64;
    for step in &request.steps {
        let (capability, selector, timeout_ms) = match step {
            BrowserStep::Navigate {
                url, timeout_ms, ..
            } => {
                if url.len() > 2048 {
                    return Err(PluginError::Permanent(
                        "browser URL exceeds the 2048 byte limit".to_owned(),
                    ));
                }
                authorize_browser_url(manifest, grants, url, "navigate")?;
                current_url = Some(url.as_str());
                (None, None, Some(*timeout_ms))
            }
            BrowserStep::Click {
                selector,
                timeout_ms,
            }
            | BrowserStep::WaitFor {
                selector,
                timeout_ms,
            } => (Some("interact"), Some(selector.as_str()), Some(*timeout_ms)),
            BrowserStep::Fill {
                selector,
                value,
                timeout_ms,
            } => {
                if value.len() > 64 * 1024 {
                    return Err(PluginError::Permanent(
                        "browser fill value is too large".to_owned(),
                    ));
                }
                (Some("interact"), Some(selector.as_str()), Some(*timeout_ms))
            }
            BrowserStep::WaitForIdle { timeout_ms } => (None, None, Some(*timeout_ms)),
            BrowserStep::Wait { duration_ms } => {
                if *duration_ms == 0 || *duration_ms > 10_000 {
                    return Err(PluginError::Permanent(
                        "browser wait must be between 1 and 10000 ms".to_owned(),
                    ));
                }
                fixed_wait_ms = fixed_wait_ms.saturating_add(*duration_ms);
                (None, None, None)
            }
            BrowserStep::ExtractText {
                selector,
                timeout_ms,
            } => (
                Some("extract_text"),
                Some(selector.as_str()),
                Some(*timeout_ms),
            ),
            BrowserStep::Screenshot {
                selector,
                format,
                quality,
                ..
            } => {
                if quality.is_some_and(|quality| quality == 0 || quality > 100)
                    || matches!(format, plugin_api::BrowserScreenshotFormat::Png)
                        && quality.is_some()
                {
                    return Err(PluginError::Permanent(
                        "browser screenshot quality is only valid for JPEG and must be 1..=100"
                            .to_owned(),
                    ));
                }
                (Some("screenshot"), selector.as_deref(), None)
            }
        };
        if selector.is_some_and(|selector| selector.is_empty() || selector.len() > 1024) {
            return Err(PluginError::Permanent(
                "browser selector must contain 1 to 1024 bytes".to_owned(),
            ));
        }
        if timeout_ms.is_some_and(|timeout| timeout == 0 || timeout > 15_000) {
            return Err(PluginError::Permanent(
                "browser step timeout must be between 1 and 15000 ms".to_owned(),
            ));
        }
        if let Some(capability) = capability {
            let url = current_url.ok_or_else(|| {
                PluginError::Permanent(
                    "browser interaction requires a preceding navigate step".to_owned(),
                )
            })?;
            authorize_browser_url(manifest, grants, url, capability)?;
        }
    }
    if fixed_wait_ms > 15_000 {
        return Err(PluginError::Permanent(
            "browser fixed waits exceed the 15 second task limit".to_owned(),
        ));
    }
    Ok(())
}

fn authorize_browser_url(
    manifest: &PluginManifest,
    grants: &BTreeSet<String>,
    value: &str,
    operation: &str,
) -> Result<(), PluginError> {
    let url = url::Url::parse(value)
        .map_err(|_| PluginError::Permanent("browser URL must be absolute".to_owned()))?;
    if !matches!(url.scheme(), "http" | "https") || url.username() != "" || url.password().is_some()
    {
        return Err(PluginError::PermissionDenied(
            "browser URL scheme or credentials are not allowed".to_owned(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| PluginError::Permanent("browser URL is missing a host".to_owned()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| PluginError::Permanent("browser URL is missing a port".to_owned()))?;
    let capability = format!("browser.origin.{}.{host}:{port}.{operation}", url.scheme());
    let allowed = manifest.permissions.browser.iter().any(|permission| {
        permission.scheme == url.scheme()
            && permission.host == host
            && permission.port == port
            && permission.capabilities.contains(operation)
            && permission
                .path_prefixes
                .iter()
                .any(|prefix| url_path_matches_prefix(url.path(), prefix))
    });
    if !allowed || !grants.contains(&capability) {
        return Err(PluginError::PermissionDenied(format!(
            "browser URL is not granted for {operation}"
        )));
    }
    Ok(())
}

fn message_target(target: PluginMessageTarget) -> bot_core::MessageTarget {
    match target {
        PluginMessageTarget::Group { group_id } => bot_core::MessageTarget::Group { group_id },
        PluginMessageTarget::Private { user_id } => bot_core::MessageTarget::Private { user_id },
        PluginMessageTarget::Channel { channel_id } => {
            bot_core::MessageTarget::Channel { channel_id }
        }
        PluginMessageTarget::GuildDirect { guild_id } => {
            bot_core::MessageTarget::GuildDirect { guild_id }
        }
    }
}

fn browser_plugin_error(error: BrowserExecutionError) -> PluginError {
    match error {
        BrowserExecutionError::Unavailable(message) | BrowserExecutionError::Worker(message) => {
            PluginError::Transient(message)
        }
        BrowserExecutionError::Denied(message) => PluginError::PermissionDenied(message),
        BrowserExecutionError::InvalidRequest(message) => PluginError::Permanent(message),
        BrowserExecutionError::ResourceExhausted(message) => {
            PluginError::ResourceExhausted(message)
        }
    }
}

pub(super) fn adapter_command_error(error: &AdapterError) -> PluginError {
    match error {
        AdapterError::ActionUnknown(_) | AdapterError::Transport(_) => {
            PluginError::Transient(error.to_string())
        }
        AdapterError::Configuration(_)
        | AdapterError::Action(_)
        | AdapterError::EventAdapterMismatch { .. }
        | AdapterError::EventQueueClosed => PluginError::Permanent(error.to_string()),
    }
}

fn http_plugin_error(error: HttpExecutionError) -> PluginError {
    match error {
        HttpExecutionError::Denied(message) => PluginError::PermissionDenied(message),
        HttpExecutionError::InvalidRequest(message) => PluginError::Permanent(message),
        HttpExecutionError::ResponseTooLarge => PluginError::ResourceExhausted(error.to_string()),
        HttpExecutionError::Dns(_) | HttpExecutionError::NonPublicAddress => {
            PluginError::PermissionDenied(error.to_string())
        }
        HttpExecutionError::Transport(_) => PluginError::Transient(error.to_string()),
    }
}

pub(super) fn context_command_error(error: &ContextError) -> PluginError {
    match error {
        ContextError::Adapter(AdapterError::ActionUnknown(_) | AdapterError::Transport(_)) => {
            PluginError::Transient(error.to_string())
        }
        ContextError::MissingReplyTarget
        | ContextError::Adapter(
            AdapterError::Configuration(_)
            | AdapterError::Action(_)
            | AdapterError::EventAdapterMismatch { .. }
            | AdapterError::EventQueueClosed,
        ) => PluginError::Permanent(error.to_string()),
    }
}

pub(super) fn failed_completion(
    source_event_id: &str,
    invocation_id: &str,
    command: &PluginCommand,
    error: &PluginError,
) -> ActionCompleted {
    let (status, retryable, code) = match error {
        PluginError::PermissionDenied(_) => (ActionStatus::Denied, false, "permission_denied"),
        PluginError::ResourceExhausted(_) => (ActionStatus::Failed, false, "resource_exhausted"),
        PluginError::ResourceExhaustedTrap(_) => {
            (ActionStatus::Failed, false, "resource_exhausted")
        }
        PluginError::GuestTrap(_) => (ActionStatus::Failed, false, "guest_trap"),
        PluginError::Transient(_) => (ActionStatus::Unknown, false, "result_unknown"),
        PluginError::InvalidConfig(_) => (ActionStatus::Failed, false, "invalid_config"),
        PluginError::Permanent(_) => (ActionStatus::Failed, false, "permanent"),
    };
    ActionCompleted {
        source_event_id: source_event_id.to_owned(),
        source_invocation_id: invocation_id.to_owned(),
        command_id: command.command_id.clone(),
        kind: command.kind.clone(),
        status,
        retryable,
        result: None,
        error_code: Some(code.to_owned()),
        error_message: Some(error.to_string()),
    }
}

pub(super) const fn action_status_name(status: ActionStatus) -> &'static str {
    match status {
        ActionStatus::Succeeded => "succeeded",
        ActionStatus::Failed => "failed",
        ActionStatus::Denied => "denied",
        ActionStatus::TimedOut => "timed_out",
        ActionStatus::Unknown => "unknown",
        ActionStatus::Cancelled => "cancelled",
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use bot_core::{
        Action, ActionResult, Adapter, AdapterError, AdapterId, EventSender, ShutdownSignal,
    };
    use plugin_api::{PluginCommand, PluginError, PluginManifest};
    use serde_json::{Value, json};

    use crate::{
        AssetStore, OutboxOrigin, SecureHttpExecutor, TrustedPlatformQuery,
        UnavailableBrowserExecutor,
    };

    use super::{ExecutionOrigin, authorize_browser_url, execute_context_command};

    #[derive(Debug)]
    struct QueryAdapter {
        id: AdapterId,
        platform: &'static str,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Adapter for QueryAdapter {
        fn id(&self) -> &AdapterId {
            &self.id
        }

        fn platform(&self) -> &'static str {
            self.platform
        }

        async fn run(
            &self,
            events: EventSender,
            mut shutdown: ShutdownSignal,
        ) -> Result<(), AdapterError> {
            events.mark_ready();
            shutdown.cancelled().await;
            Ok(())
        }

        async fn execute(&self, action: Action) -> Result<ActionResult, AdapterError> {
            if let Action::Platform { ref name, .. } = action {
                assert_eq!(name, "qq.guild.api-permission.list");
            } else {
                assert!(matches!(action, Action::Reply { .. }));
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ActionResult {
                message_id: None,
                raw: json!({"apis":[]}),
            })
        }
    }

    fn platform_query_command() -> PluginCommand {
        PluginCommand {
            command_id: "permissions".to_owned(),
            kind: "qq.guild.api-permission.list".to_owned(),
            idempotency_key: None,
            deadline_ms: None,
            payload: json!({"guild_id":"guild-id"}),
        }
    }

    fn platform_query_manifest() -> PluginManifest {
        PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.query-boundary"
                version = "1.0.0"
                protocol = ">=1.0,<2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "Query Boundary"
            "#,
        )
        .unwrap()
    }

    struct TransferHttp;

    #[async_trait::async_trait]
    impl crate::HttpExecutor for TransferHttp {
        async fn execute(
            &self,
            _: &[plugin_api::HttpPermission],
            _: &BTreeSet<String>,
            request: &plugin_api::HttpRequest,
        ) -> Result<plugin_api::HttpResponse, crate::HttpExecutionError> {
            let (status, body) = match request.method.as_str() {
                "GET" => {
                    assert!(request.body.is_none());
                    (
                        if request.url.ends_with("missing") {
                            404
                        } else {
                            200
                        },
                        vec![0xff; 1_100_000],
                    )
                }
                "POST" => {
                    assert_eq!(
                        request.url,
                        "https://uploads.github.com/repos/a/b/releases/1/assets?name=a.png"
                    );
                    assert_eq!(request.headers["content-type"], "image/png");
                    assert_eq!(request.body.as_ref().unwrap(), &vec![0xff; 1_100_000]);
                    (201, br#"{"id":1}"#.to_vec())
                }
                _ => panic!("unexpected method"),
            };
            Ok(plugin_api::HttpResponse {
                status,
                body,
                headers: BTreeMap::from([(
                    "Content-Type".into(),
                    "image/png; charset=binary".into(),
                )]),
                final_url: request.url.clone(),
            })
        }
    }

    #[tokio::test]
    async fn transfers_keep_binary_out_of_receipts_and_restrict_asset_access() {
        let mut manifest = platform_query_manifest();
        manifest.protocol = ">=1.9,<2".into();
        manifest
            .permissions
            .actions
            .extend(["http.download".into(), "http.upload".into()]);
        for (host, method) in [("cdn.example.org", "GET"), ("uploads.github.com", "POST")] {
            manifest.permissions.http.push(plugin_api::HttpPermission {
                host: host.into(),
                port: 443,
                methods: BTreeSet::from([method.into()]),
                path_prefixes: BTreeSet::from(["/".into()]),
                credential: None,
            });
        }
        manifest.validate().unwrap();
        let assets = AssetStore::default();
        let execute = |instance: &'static str, kind: &'static str, payload: Value, grant: bool| {
            let manifest = &manifest;
            let assets = &assets;
            async move {
                let command = PluginCommand {
                    command_id: "transfer".into(),
                    kind: kind.into(),
                    payload,
                    idempotency_key: None,
                    deadline_ms: None,
                };
                execute_context_command(
                    ExecutionOrigin::Scheduled {
                        adapter_id: "unused",
                    },
                    "event",
                    &command,
                    &TransferHttp,
                    &UnavailableBrowserExecutor,
                    assets,
                    instance,
                    manifest,
                    &if grant {
                        manifest.requested_capabilities()
                    } else {
                        manifest.permissions.actions.clone()
                    },
                    &BTreeSet::new(),
                    &BTreeMap::new(),
                    None,
                )
                .await
            }
        };
        let mut get = json!({"url":"https://cdn.example.org/image","timeout_ms":5000,"max_response_bytes":2_000_000});
        let value = execute("a", "http.download", get.clone(), true)
            .await
            .unwrap();
        assert!(value.to_string().len() < 512);
        let asset: plugin_api::AssetReference = serde_json::from_value(value).unwrap();
        assert_eq!(asset.size_bytes, 1_100_000);
        assert!(assets.get_media("a", &asset.asset_id).is_err());
        get["url"] = json!("https://cdn.example.org/missing");
        assert!(execute("a", "http.download", get, true).await.is_err());
        let post = json!({"asset_id":asset.asset_id,"url":"https://uploads.github.com/repos/a/b/releases/1/assets?name=a.png","timeout_ms":5000,"max_response_bytes":4096});
        assert!(
            execute("b", "http.upload", post.clone(), true)
                .await
                .is_err()
        );
        assert!(matches!(
            execute("a", "http.upload", post.clone(), false).await,
            Err(PluginError::PermissionDenied(_))
        ));
        let response: plugin_api::HttpResponse = serde_json::from_value(
            execute("a", "http.upload", post.clone(), true)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(response.status, 201);
        assert_eq!(response.body, br#"{"id":1}"#);
        assets.remove_instance("a");
        assert!(execute("a", "http.upload", post, true).await.is_err());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn media_creation_checks_grants_and_shares_instance_asset_quotas() {
        use base64::Engine as _;
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut manifest = platform_query_manifest();
        manifest.protocol = ">=1.5,<2.0".to_owned();
        manifest
            .permissions
            .actions
            .insert("media.create".to_owned());
        let assets = AssetStore::default();
        let payload = json!({"mime_type":"image/png", "data_base64":base64::engine::general_purpose::STANDARD.encode(png.get_ref())});
        let command = PluginCommand {
            command_id: "image".to_owned(),
            kind: "media.create".to_owned(),
            payload,
            idempotency_key: None,
            deadline_ms: None,
        };
        let execute = |instance: &'static str, granted: bool, validated_image| {
            let manifest = &manifest;
            let command = &command;
            let assets = &assets;
            async move {
                execute_context_command(
                    ExecutionOrigin::Scheduled {
                        adapter_id: "unused",
                    },
                    "event",
                    command,
                    &SecureHttpExecutor::default(),
                    &UnavailableBrowserExecutor,
                    assets,
                    instance,
                    manifest,
                    &if granted {
                        manifest.requested_capabilities()
                    } else {
                        BTreeSet::new()
                    },
                    &BTreeSet::new(),
                    &BTreeMap::new(),
                    validated_image,
                )
                .await
            }
        };
        assert!(matches!(
            execute("card/a", false, None).await,
            Err(PluginError::PermissionDenied(_))
        ));
        let reference: plugin_api::AssetReference =
            serde_json::from_value(execute("card/a", true, None).await.unwrap()).unwrap();
        assert!(assets.get("card/b", &reference.asset_id).is_err());
        assert!(assets.remove("card/b", &reference.asset_id).is_err());
        assert_eq!(
            assets
                .get("card/a", &reference.asset_id)
                .unwrap()
                .data
                .as_ref(),
            png.get_ref()
        );
        for _ in 1..32 {
            execute("card/a", true, None).await.unwrap();
        }
        assert!(matches!(
            execute("card/a", true, None).await,
            Err(PluginError::ResourceExhausted(_))
        ));
        execute("card/b", true, None).await.unwrap();
        assets.remove("card/a", &reference.asset_id).unwrap();
        execute("card/a", true, None).await.unwrap();

        let receipt = super::super::media::validate_create_async(command.payload.clone())
            .await
            .unwrap();
        let mut mismatch = super::super::media::validate_create_async(command.payload.clone())
            .await
            .unwrap();
        mismatch.payload["mime_type"] = json!("image/jpeg");
        let slot = super::super::media::decoder_slots()
            .acquire()
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            execute("card/cached", true, Some(receipt)),
        )
        .await
        .expect("matching receipt must not decode twice")
        .unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(10),
                execute("card/mismatch", true, Some(mismatch)),
            )
            .await
            .is_err()
        );
        drop(slot);
    }

    async fn execute_recovered_query(
        trusted_queries: BTreeSet<TrustedPlatformQuery>,
        platform: &'static str,
    ) -> (Result<Value, PluginError>, usize) {
        let calls = Arc::new(AtomicUsize::new(0));
        let adapter: Arc<dyn Adapter> = Arc::new(QueryAdapter {
            id: AdapterId::new("query-adapter"),
            platform,
            calls: Arc::clone(&calls),
        });
        let adapters = BTreeMap::from([("query-adapter".to_owned(), adapter)]);
        let origin = OutboxOrigin {
            source_event_id: "source".to_owned(),
            adapter_id: "query-adapter".to_owned(),
            platform: Some(platform.to_owned()),
            reply_target: None,
            source_message_id: None,
            button_callback: false,
            webhook: false,
            qq_bot_mentioned: false,
            qq_command_mention: false,
        };
        let result = execute_context_command(
            ExecutionOrigin::Recovered(&origin),
            "source",
            &platform_query_command(),
            &SecureHttpExecutor::default(),
            &UnavailableBrowserExecutor,
            &AssetStore::default(),
            "dev.bkm.query-boundary/test",
            &platform_query_manifest(),
            &BTreeSet::new(),
            &trusted_queries,
            &adapters,
            None,
        )
        .await;
        (result, calls.load(Ordering::SeqCst))
    }

    #[test]
    fn browser_authorization_matches_the_exact_origin_and_path_boundary() {
        let manifest = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.browser-auth"
                version = "1.0.0"
                protocol = ">=1.1,<2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "Browser Auth"

                [[permissions.browser]]
                scheme = "https"
                host = "example.com"
                port = 443
                path_prefixes = ["/allowed"]
                capabilities = ["navigate"]
            "#,
        )
        .unwrap();
        let grants = manifest.requested_capabilities();

        authorize_browser_url(
            &manifest,
            &grants,
            "https://example.com/allowed/page",
            "navigate",
        )
        .unwrap();
        for denied in [
            "http://example.com:443/allowed/page",
            "https://example.com/allowed-private",
        ] {
            assert!(matches!(
                authorize_browser_url(&manifest, &grants, denied, "navigate"),
                Err(PluginError::PermissionDenied(_))
            ));
        }
    }

    #[tokio::test]
    async fn trusted_platform_queries_are_closed_and_platform_bound() {
        let allowed = BTreeSet::from([TrustedPlatformQuery::QqGuildApiPermissionList]);

        let (ordinary, calls) = execute_recovered_query(BTreeSet::new(), "qq.official").await;
        assert!(matches!(ordinary, Err(PluginError::Permanent(_))));
        assert_eq!(calls, 0);

        let (wrong_platform, calls) = execute_recovered_query(allowed.clone(), "onebot11").await;
        assert!(
            matches!(wrong_platform, Err(PluginError::Permanent(message)) if message.contains("requires platform `qq.official`"))
        );
        assert_eq!(calls, 0);

        let (recovered, calls) = execute_recovered_query(allowed.clone(), "qq.official").await;
        assert_eq!(recovered.unwrap()["raw"]["apis"], json!([]));
        assert_eq!(calls, 1);

        let scheduled = execute_context_command(
            ExecutionOrigin::Scheduled {
                adapter_id: "query-adapter",
            },
            "source",
            &platform_query_command(),
            &SecureHttpExecutor::default(),
            &UnavailableBrowserExecutor,
            &AssetStore::default(),
            "dev.bkm.query-boundary/test",
            &platform_query_manifest(),
            &BTreeSet::new(),
            &allowed,
            &BTreeMap::new(),
            None,
        )
        .await;
        assert!(
            matches!(scheduled, Err(PluginError::Permanent(message)) if message.contains("unavailable for scheduled events"))
        );
    }
}
