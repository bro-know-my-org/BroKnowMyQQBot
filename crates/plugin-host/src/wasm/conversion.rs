//! Conversion between BPP Rust types and generated WIT bindings.

use super::{
    ActionCompleted, BTreeMap, BTreeSet, BrowserColorScheme, BrowserRun, BrowserScreenshotFormat,
    BrowserStep, BrowserViewport, BrowserWaitUntil, Event, HandlerOutput, HttpRequest, MediaReply,
    MediaSend, MemoryLimitExceeded, MessageSegment, MessageTarget, PluginCommand, PluginDiagnostic,
    PluginError, PluginEventEnvelope, PluginMessageTarget, ScheduleCancel, ScheduleCreate,
    ScheduleTriggered, StateOp, StateValue, StoreData, Value, json, types,
};

const MAX_ENCODED_VALUE_BYTES: usize = 1024 * 1024;

#[cfg(test)]
#[test]
fn media_create_variant_preserves_shared_json_payload() {
    let command = plugin_command(types::Command {
        command_id: "create".to_owned(),
        idempotency_key: None,
        deadline_ms: None,
        payload: types::CommandPayload::MediaCreate(types::MediaCreateCommand {
            mime_type: "image/png".to_owned(),
            data_base64: "AA==".to_owned(),
        }),
    })
    .unwrap();
    assert_eq!(command.kind, "media.create");
    assert_eq!(
        command.payload,
        json!({"mime_type":"image/png","data_base64":"AA=="})
    );
}

pub(super) fn config_entries(config: &BTreeMap<String, Value>) -> Vec<types::ConfigEntry> {
    config
        .iter()
        .map(|(key, value)| types::ConfigEntry {
            key: key.clone(),
            value: StoreData::encoded_json(value),
        })
        .collect()
}

pub(super) fn state_entries(state: &BTreeMap<String, StateValue>) -> Vec<types::StateEntry> {
    state
        .iter()
        .map(|(key, value)| types::StateEntry {
            key: key.clone(),
            value: value.value.clone(),
            revision: value.revision,
        })
        .collect()
}

pub(super) fn state_op(operation: types::StateOp) -> StateOp {
    match operation {
        types::StateOp::Put(put) => StateOp::Put {
            key: put.key,
            value: put.value,
            expected_revision: put.expected_revision,
        },
        types::StateOp::Delete(delete) => StateOp::Delete {
            key: delete.key,
            expected_revision: delete.expected_revision,
        },
    }
}

pub(super) fn wit_event(event: &PluginEventEnvelope) -> Result<types::EventEnvelope, PluginError> {
    let payload = match event.event_type.as_str() {
        "message.created" => match serde_json::from_value::<Event>(event.payload.clone())
            .map_err(|error| PluginError::Permanent(error.to_string()))?
        {
            Event::Message(message) => types::EventPayload::MessageCreated(types::MessageCreated {
                message_id: message.message_id,
                target: wit_target(message.target),
                sender: types::Sender {
                    id: message.sender.id,
                    display_name: message.sender.display_name,
                },
                text: message.text,
                segments: message.segments.into_iter().map(wit_segment).collect(),
                reply_to: message.reply_to,
            }),
            _ => {
                return Err(PluginError::Permanent(
                    "message event payload mismatch".to_owned(),
                ));
            }
        },
        "action.completed" => {
            let completion: ActionCompleted = serde_json::from_value(event.payload.clone())
                .map_err(|error| PluginError::Permanent(error.to_string()))?;
            types::EventPayload::ActionCompleted(types::ActionCompleted {
                source_event_id: completion.source_event_id,
                source_invocation_id: completion.source_invocation_id,
                command_id: completion.command_id,
                kind: completion.kind,
                status: match completion.status {
                    plugin_api::ActionStatus::Succeeded => types::ActionStatus::Succeeded,
                    plugin_api::ActionStatus::Failed => types::ActionStatus::Failed,
                    plugin_api::ActionStatus::Denied => types::ActionStatus::Denied,
                    plugin_api::ActionStatus::TimedOut => types::ActionStatus::TimedOut,
                    plugin_api::ActionStatus::Unknown => types::ActionStatus::Unknown,
                    plugin_api::ActionStatus::Cancelled => types::ActionStatus::Cancelled,
                },
                retryable: completion.retryable,
                result_data: completion.result.as_ref().map(StoreData::encoded_json),
                error_code: completion.error_code,
                error_message: completion.error_message,
            })
        }
        "schedule.triggered" => {
            let triggered: ScheduleTriggered = serde_json::from_value(event.payload.clone())
                .map_err(|error| PluginError::Permanent(error.to_string()))?;
            types::EventPayload::ScheduleTriggered(types::ScheduleTriggered {
                task_id: triggered.task_id,
                scheduled_at_ms: triggered.scheduled_at_ms,
                payload: StoreData::encoded_json(&triggered.payload),
            })
        }
        "notice.received" => types::EventPayload::Notice(StoreData::encoded_json(&event.payload)),
        "request.received" => types::EventPayload::Request(StoreData::encoded_json(&event.payload)),
        "lifecycle.changed" => {
            types::EventPayload::Lifecycle(StoreData::encoded_json(&event.payload))
        }
        _ => types::EventPayload::Opaque(StoreData::encoded_json(&event.payload)),
    };
    Ok(types::EventEnvelope {
        protocol_version: event.protocol_version.clone(),
        event_id: event.event_id.clone(),
        delivery_id: event.delivery_id.clone(),
        invocation_id: event.invocation_id.clone(),
        occurred_at_ms: event.occurred_at_ms,
        received_at_ms: event.received_at_ms,
        adapter_id: event.adapter_id.clone(),
        event_type: event.event_type.clone(),
        trace_id: event.trace_id.clone(),
        payload,
        extensions: event
            .extensions
            .iter()
            .map(|extension| types::ExtensionPayload {
                namespace: extension.namespace.clone(),
                schema_version: extension.schema_version.clone(),
                content_type: extension.content_type.clone(),
                data: extension.data.clone(),
            })
            .collect(),
    })
}

pub(super) fn wit_target(target: MessageTarget) -> types::MessageTarget {
    match target {
        MessageTarget::Group { group_id } => types::MessageTarget::Group(group_id),
        MessageTarget::Private { user_id } => types::MessageTarget::Private(user_id),
        MessageTarget::Channel { channel_id } => types::MessageTarget::Channel(channel_id),
        MessageTarget::GuildDirect { guild_id } => types::MessageTarget::GuildDirect(guild_id),
    }
}

pub(super) fn wit_segment(segment: MessageSegment) -> types::MessageSegment {
    match segment {
        MessageSegment::Text { text } => types::MessageSegment::Text(text),
        MessageSegment::Platform { kind, data } => {
            types::MessageSegment::Opaque(StoreData::encoded_json(&json!({
                "kind": kind,
                "data": data,
            })))
        }
    }
}

#[test]
fn transfer_commands_project_only_metadata() {
    use super::exports::bkm::plugin::transfer_handler as wit;
    let cmd = |id: &str, payload| wit::Command {
        command_id: id.into(),
        idempotency_key: None,
        deadline_ms: Some(5000),
        payload,
    };
    let output = transfer_output(wit::Output {
        disposition: types::Disposition::Continue,
        state_ops: vec![],
        diagnostics: vec![],
        commands: vec![
            cmd(
                "get",
                wit::TransferPayload::HttpDownload(wit::HttpDownloadCommand {
                    url: "https://cdn.example.org/a".into(),
                    headers: vec![],
                    timeout_ms: 3000,
                    max_response_bytes: 8_000_000,
                }),
            ),
            cmd(
                "post",
                wit::TransferPayload::HttpUpload(wit::HttpUploadCommand {
                    asset_id: "asset".into(),
                    url: "https://uploads.github.com/".into(),
                    headers: vec![types::HttpHeader {
                        name: "Accept".into(),
                        value: "application/json".into(),
                    }],
                    timeout_ms: 4000,
                    max_response_bytes: 4096,
                }),
            ),
        ],
    })
    .unwrap();
    assert_eq!(output.commands[0].kind, "http.download");
    assert_eq!(output.commands[0].payload["max_response_bytes"], 8_000_000);
    assert_eq!(output.commands[1].kind, "http.upload");
    assert_eq!(output.commands[1].payload["asset_id"], "asset");
    assert_eq!(
        output.commands[1].payload["headers"]["Accept"],
        "application/json"
    );
    assert!(output.commands[1].payload.get("body").is_none());
}

fn transfer_headers(
    items: Vec<types::HttpHeader>,
    strings: usize,
    total: &mut usize,
) -> Result<BTreeMap<String, String>, PluginError> {
    use crate::http::{MAX_REQUEST_HEADER_BYTES, MAX_REQUEST_HEADERS};
    let invalid = || PluginError::Permanent("invalid or excessive transfer metadata".into());
    if items.len() > MAX_REQUEST_HEADERS {
        return Err(invalid());
    }
    let mut bytes = 0usize;
    let mut seen = BTreeSet::new();
    let mut headers = BTreeMap::new();
    for header in items {
        bytes = bytes
            .saturating_add(header.name.len())
            .saturating_add(header.value.len());
        if bytes > MAX_REQUEST_HEADER_BYTES || !seen.insert(header.name.to_ascii_lowercase()) {
            return Err(invalid());
        }
        headers.insert(header.name, header.value);
    }
    *total = total.saturating_add(bytes).saturating_add(strings);
    if *total > MAX_ENCODED_VALUE_BYTES {
        return Err(invalid());
    }
    Ok(headers)
}

#[test]
fn transfer_headers_reject_duplicates_and_excess_bytes() {
    let header = |name: &str| types::HttpHeader {
        name: name.into(),
        value: "v".into(),
    };
    for name in ["Accept", "accept"] {
        assert!(transfer_headers(vec![header("Accept"), header(name)], 0, &mut 0).is_err());
    }
    assert!(transfer_headers(vec![header("x")], MAX_ENCODED_VALUE_BYTES, &mut 0).is_err());
    assert!(transfer_headers(vec![header(&"x".repeat(32769))], 0, &mut 0).is_err());
}

pub(super) fn transfer_output(
    output: super::exports::bkm::plugin::transfer_handler::Output,
) -> Result<HandlerOutput, PluginError> {
    use super::exports::bkm::plugin::transfer_handler::TransferPayload;
    validate_wit_commands(
        output.commands.len(),
        output.commands.iter().filter_map(|cmd| match &cmd.payload {
            TransferPayload::Core(payload) => Some(payload),
            _ => None,
        }),
        true,
    )?;
    let mut total = 0;
    let commands = output
        .commands
        .into_iter()
        .map(|cmd| {
            let metadata = cmd
                .command_id
                .len()
                .saturating_add(cmd.idempotency_key.as_ref().map_or(0, String::len));
            let (kind, payload) = match cmd.payload {
                TransferPayload::Core(payload) => {
                    return plugin_command(types::Command {
                        command_id: cmd.command_id,
                        idempotency_key: cmd.idempotency_key,
                        deadline_ms: cmd.deadline_ms,
                        payload,
                    });
                }
                TransferPayload::HttpDownload(r) => (
                    "http.download",
                    serde_json::to_value(plugin_api::HttpDownload {
                        headers: transfer_headers(
                            r.headers,
                            metadata.saturating_add(r.url.len()),
                            &mut total,
                        )?,
                        url: r.url,
                        timeout_ms: r.timeout_ms,
                        max_response_bytes: r.max_response_bytes,
                    }),
                ),
                TransferPayload::HttpUpload(r) => (
                    "http.upload",
                    serde_json::to_value(plugin_api::HttpUpload {
                        headers: transfer_headers(
                            r.headers,
                            metadata
                                .saturating_add(r.url.len())
                                .saturating_add(r.asset_id.len()),
                            &mut total,
                        )?,
                        asset_id: r.asset_id,
                        url: r.url,
                        timeout_ms: r.timeout_ms,
                        max_response_bytes: r.max_response_bytes,
                    }),
                ),
            };
            Ok(PluginCommand {
                command_id: cmd.command_id,
                idempotency_key: cmd.idempotency_key,
                deadline_ms: cmd.deadline_ms,
                kind: kind.into(),
                payload: payload.map_err(|e| PluginError::Permanent(e.to_string()))?,
            })
        })
        .collect::<Result<_, PluginError>>()?;
    Ok(handler_output_parts(
        output.disposition,
        output.state_ops,
        commands,
        output.diagnostics,
    ))
}

pub(super) fn handler_output(output: types::HandlerOutput) -> Result<HandlerOutput, PluginError> {
    validate_wit_commands(
        output.commands.len(),
        output.commands.iter().map(|command| &command.payload),
        true,
    )?;
    Ok(handler_output_parts(
        output.disposition,
        output.state_ops,
        output
            .commands
            .into_iter()
            .map(plugin_command)
            .collect::<Result<_, _>>()?,
        output.diagnostics,
    ))
}

pub(super) fn validate_wit_commands<'a>(
    len: usize,
    payloads: impl Iterator<Item = &'a types::CommandPayload>,
    validate_requests: bool,
) -> Result<(), PluginError> {
    if len > crate::runtime::MAX_COMMANDS {
        return Err(PluginError::Permanent(
            "plugin output exceeds the 32 command limit".to_owned(),
        ));
    }
    let mut browser_bytes = 0_usize;
    for payload in payloads {
        if let types::CommandPayload::BrowserRun(request) = payload {
            if validate_requests {
                validate_wit_browser_request(request)?;
            }
            browser_bytes = browser_bytes.saturating_add(wit_browser_request_size(request));
        }
    }
    if browser_bytes > MAX_ENCODED_VALUE_BYTES {
        return Err(PluginError::Permanent(
            "browser commands exceed the aggregate 1 MiB output limit".to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn handler_output_parts(
    disposition: types::Disposition,
    state_ops: Vec<types::StateOp>,
    commands: Vec<PluginCommand>,
    diagnostics: Vec<types::Diagnostic>,
) -> HandlerOutput {
    HandlerOutput {
        disposition: match disposition {
            types::Disposition::Continue => plugin_api::Disposition::Continue,
            types::Disposition::Stop => plugin_api::Disposition::Stop,
            types::Disposition::Ignore => plugin_api::Disposition::Ignore,
        },
        state_ops: state_ops.into_iter().map(state_op).collect(),
        commands,
        diagnostics: diagnostics.into_iter().map(plugin_diagnostic).collect(),
    }
}

fn wit_browser_request_size(request: &types::BrowserRunCommand) -> usize {
    let mut size = 256_usize
        .saturating_add(request.steps.len().saturating_mul(64))
        .saturating_add(request.extra_headers.len().saturating_mul(64))
        .saturating_add(
            request
                .user_agent
                .as_ref()
                .map_or(0, |value| json_string_upper_bound(value)),
        )
        .saturating_add(
            request
                .locale
                .as_ref()
                .map_or(0, |value| json_string_upper_bound(value)),
        )
        .saturating_add(
            request
                .timezone
                .as_ref()
                .map_or(0, |value| json_string_upper_bound(value)),
        );
    for header in &request.extra_headers {
        size = size
            .saturating_add(json_string_upper_bound(&header.name))
            .saturating_add(json_string_upper_bound(&header.value));
    }
    for step in &request.steps {
        size = size.saturating_add(match step {
            types::BrowserStep::Navigate(step) => json_string_upper_bound(&step.url),
            types::BrowserStep::Click(step) => json_string_upper_bound(&step.selector),
            types::BrowserStep::Fill(step) => json_string_upper_bound(&step.selector)
                .saturating_add(json_string_upper_bound(&step.value)),
            types::BrowserStep::WaitFor(step) => json_string_upper_bound(&step.selector),
            types::BrowserStep::ExtractText(step) => json_string_upper_bound(&step.selector),
            types::BrowserStep::Screenshot(step) => step
                .selector
                .as_ref()
                .map_or(0, |value| json_string_upper_bound(value)),
            types::BrowserStep::WaitForIdle(_) | types::BrowserStep::Wait(_) => 0,
        });
    }
    size
}

fn json_string_upper_bound(value: &str) -> usize {
    value.len().saturating_mul(6).saturating_add(2)
}

pub(super) fn plugin_command(command: types::Command) -> Result<PluginCommand, PluginError> {
    convert_command(command, true)
}

#[allow(clippy::too_many_lines)]
pub(super) fn convert_command(
    command: types::Command,
    validate_requests: bool,
) -> Result<PluginCommand, PluginError> {
    let (kind, payload) = match command.payload {
        types::CommandPayload::MediaCreate(create) => (
            "media.create".to_owned(),
            json!({"mime_type": create.mime_type, "data_base64": create.data_base64}),
        ),
        types::CommandPayload::MessageReply(reply) => (
            "message.reply".to_owned(),
            json!({"content": reply.content}),
        ),
        types::CommandPayload::MessageSend(send) => (
            "message.send".to_owned(),
            json!({
                "target": core_target(send.target),
                "content": send.content,
            }),
        ),
        types::CommandPayload::MediaReply(reply) => (
            "media.reply".to_owned(),
            serde_json::to_value(MediaReply {
                asset_id: reply.asset_id,
                caption: reply.caption,
                consume: reply.consume,
            })
            .map_err(|error| PluginError::Permanent(error.to_string()))?,
        ),
        types::CommandPayload::MediaSend(send) => (
            "media.send".to_owned(),
            serde_json::to_value(MediaSend {
                target: plugin_target(send.target),
                asset_id: send.asset_id,
                caption: send.caption,
                consume: send.consume,
            })
            .map_err(|error| PluginError::Permanent(error.to_string()))?,
        ),
        types::CommandPayload::HttpRequest(request) => {
            let request = HttpRequest {
                method: request.method,
                url: request.url,
                headers: request
                    .headers
                    .into_iter()
                    .map(|header| (header.name, header.value))
                    .collect(),
                body: request.body,
                timeout_ms: request.timeout_ms,
                max_response_bytes: request.max_response_bytes,
            };
            (
                "http.request".to_owned(),
                serde_json::to_value(request)
                    .map_err(|error| PluginError::Permanent(error.to_string()))?,
            )
        }
        types::CommandPayload::BrowserRun(request) => {
            if validate_requests {
                validate_wit_browser_request(&request)?;
            }
            let mut header_names = BTreeSet::new();
            let mut extra_headers = BTreeMap::new();
            for header in request.extra_headers {
                if validate_requests && !header_names.insert(header.name.to_ascii_lowercase()) {
                    return Err(PluginError::Permanent(format!(
                        "duplicate browser header `{}`",
                        header.name
                    )));
                }
                extra_headers.insert(header.name, header.value);
            }
            let request = BrowserRun {
                steps: request.steps.into_iter().map(browser_step).collect(),
                viewport: BrowserViewport {
                    width: request.viewport.width,
                    height: request.viewport.height,
                    device_scale_factor: request.viewport.device_scale_factor,
                },
                user_agent: request.user_agent,
                locale: request.locale,
                timezone: request.timezone,
                color_scheme: request.color_scheme.map(|scheme| match scheme {
                    types::BrowserColorScheme::Light => BrowserColorScheme::Light,
                    types::BrowserColorScheme::Dark => BrowserColorScheme::Dark,
                    types::BrowserColorScheme::NoPreference => BrowserColorScheme::NoPreference,
                }),
                extra_headers,
            };
            (
                "browser.run".to_owned(),
                serde_json::to_value(request)
                    .map_err(|error| PluginError::Permanent(error.to_string()))?,
            )
        }
        types::CommandPayload::ScheduleCreate(create) if !validate_requests => (
            "schedule.create".to_owned(),
            json!({
                "task_id": create.task_id,
                "run_at_ms": create.run_at_ms,
                "payload": {
                    "schema_version": create.payload.schema_version,
                    "content_type": create.payload.content_type,
                    "data": create.payload.data,
                },
            }),
        ),
        types::CommandPayload::ScheduleCreate(create) => {
            let payload = decode_json(&create.payload)?;
            let create = ScheduleCreate {
                task_id: create.task_id,
                run_at_ms: create.run_at_ms,
                payload,
            };
            (
                "schedule.create".to_owned(),
                serde_json::to_value(create)
                    .map_err(|error| PluginError::Permanent(error.to_string()))?,
            )
        }
        types::CommandPayload::ScheduleCancel(cancel) => {
            let cancel = ScheduleCancel {
                task_id: cancel.task_id,
            };
            (
                "schedule.cancel".to_owned(),
                serde_json::to_value(cancel)
                    .map_err(|error| PluginError::Permanent(error.to_string()))?,
            )
        }
    };
    Ok(PluginCommand {
        command_id: command.command_id,
        kind,
        idempotency_key: command.idempotency_key,
        deadline_ms: command.deadline_ms,
        payload,
    })
}

fn validate_wit_browser_request(request: &types::BrowserRunCommand) -> Result<(), PluginError> {
    if request.steps.is_empty()
        || request.steps.len() > 32
        || request.extra_headers.len() > 32
        || request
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
        || request
            .extra_headers
            .iter()
            .any(|header| header.name.len() > 128 || header.value.len() > 4096)
        || request.steps.iter().any(wit_browser_step_exceeds_limits)
    {
        return Err(PluginError::Permanent(
            "browser request exceeds Host count or field-size limits".to_owned(),
        ));
    }
    Ok(())
}

fn wit_browser_step_exceeds_limits(step: &types::BrowserStep) -> bool {
    match step {
        types::BrowserStep::Navigate(step) => step.url.len() > 2048,
        types::BrowserStep::Click(step) => step.selector.len() > 1024,
        types::BrowserStep::WaitFor(step) => step.selector.len() > 1024,
        types::BrowserStep::ExtractText(step) => step.selector.len() > 1024,
        types::BrowserStep::Fill(step) => {
            step.selector.len() > 1024 || step.value.len() > 64 * 1024
        }
        types::BrowserStep::Screenshot(step) => step
            .selector
            .as_ref()
            .is_some_and(|selector| selector.len() > 1024),
        types::BrowserStep::WaitForIdle(_) | types::BrowserStep::Wait(_) => false,
    }
}

fn browser_step(step: types::BrowserStep) -> BrowserStep {
    match step {
        types::BrowserStep::Navigate(step) => BrowserStep::Navigate {
            url: step.url,
            wait_until: match step.wait_until {
                types::BrowserWaitUntil::Load => BrowserWaitUntil::Load,
                types::BrowserWaitUntil::DomContentLoaded => BrowserWaitUntil::DomContentLoaded,
                types::BrowserWaitUntil::NetworkIdle => BrowserWaitUntil::NetworkIdle,
            },
            timeout_ms: step.timeout_ms,
        },
        types::BrowserStep::Click(step) => BrowserStep::Click {
            selector: step.selector,
            timeout_ms: step.timeout_ms,
        },
        types::BrowserStep::Fill(step) => BrowserStep::Fill {
            selector: step.selector,
            value: step.value,
            timeout_ms: step.timeout_ms,
        },
        types::BrowserStep::WaitFor(step) => BrowserStep::WaitFor {
            selector: step.selector,
            timeout_ms: step.timeout_ms,
        },
        types::BrowserStep::WaitForIdle(step) => BrowserStep::WaitForIdle {
            timeout_ms: step.timeout_ms,
        },
        types::BrowserStep::Wait(step) => BrowserStep::Wait {
            duration_ms: step.duration_ms,
        },
        types::BrowserStep::ExtractText(step) => BrowserStep::ExtractText {
            selector: step.selector,
            timeout_ms: step.timeout_ms,
        },
        types::BrowserStep::Screenshot(step) => BrowserStep::Screenshot {
            selector: step.selector,
            full_page: step.full_page,
            format: match step.format {
                types::BrowserScreenshotFormat::Png => BrowserScreenshotFormat::Png,
                types::BrowserScreenshotFormat::Jpeg => BrowserScreenshotFormat::Jpeg,
            },
            quality: step.quality,
        },
    }
}

fn plugin_target(target: types::MessageTarget) -> PluginMessageTarget {
    match target {
        types::MessageTarget::Group(group_id) => PluginMessageTarget::Group { group_id },
        types::MessageTarget::Private(user_id) => PluginMessageTarget::Private { user_id },
        types::MessageTarget::Channel(channel_id) => PluginMessageTarget::Channel { channel_id },
        types::MessageTarget::GuildDirect(guild_id) => {
            PluginMessageTarget::GuildDirect { guild_id }
        }
    }
}

pub(super) fn core_target(target: types::MessageTarget) -> MessageTarget {
    match target {
        types::MessageTarget::Group(group_id) => MessageTarget::Group { group_id },
        types::MessageTarget::Private(user_id) => MessageTarget::Private { user_id },
        types::MessageTarget::Channel(channel_id) => MessageTarget::Channel { channel_id },
        types::MessageTarget::GuildDirect(guild_id) => MessageTarget::GuildDirect { guild_id },
    }
}

pub(super) fn decode_json(value: &types::EncodedValue) -> Result<Value, PluginError> {
    if value.data.len() > MAX_ENCODED_VALUE_BYTES {
        return Err(PluginError::ResourceExhausted(
            "encoded JSON payload exceeds the Host limit".to_owned(),
        ));
    }
    if value.schema_version != "1.0" {
        return Err(PluginError::Permanent(format!(
            "unsupported encoded value schema version `{}`",
            value.schema_version
        )));
    }
    if value.content_type != "application/json" {
        return Err(PluginError::Permanent(format!(
            "unsupported encoded value content type `{}`",
            value.content_type
        )));
    }
    serde_json::from_slice(&value.data).map_err(|error| PluginError::Permanent(error.to_string()))
}

pub(super) fn plugin_diagnostic(diagnostic: types::Diagnostic) -> PluginDiagnostic {
    PluginDiagnostic {
        level: match diagnostic.level {
            types::DiagnosticLevel::Debug => "debug",
            types::DiagnosticLevel::Info => "info",
            types::DiagnosticLevel::Warning => "warning",
            types::DiagnosticLevel::Error => "error",
        }
        .to_owned(),
        code: diagnostic.code,
        message: diagnostic.message,
    }
}

pub(super) fn guest_error(error: types::PluginError) -> PluginError {
    match error.code {
        types::PluginErrorCode::InvalidConfig => PluginError::InvalidConfig(error.message),
        types::PluginErrorCode::PermissionDenied => PluginError::PermissionDenied(error.message),
        types::PluginErrorCode::ResourceExhausted => PluginError::ResourceExhausted(error.message),
        types::PluginErrorCode::Transient => PluginError::Transient(error.message),
        types::PluginErrorCode::Permanent => PluginError::Permanent(error.message),
    }
}

pub(super) fn runtime_error(error: anyhow::Error) -> PluginError {
    let resource_exhausted = error.chain().any(|cause| {
        if cause.downcast_ref::<MemoryLimitExceeded>().is_some() {
            return true;
        }
        cause.downcast_ref::<wasmtime::Trap>().is_some_and(|trap| {
            matches!(trap, wasmtime::Trap::OutOfFuel | wasmtime::Trap::Interrupt)
        })
    });
    let message = format!("{error:#}");
    drop(error);
    if resource_exhausted {
        PluginError::ResourceExhaustedTrap(message)
    } else {
        PluginError::GuestTrap(message)
    }
}
