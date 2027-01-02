use std::{collections::VecDeque, sync::Arc, time::Duration};

use plugin_api::{BPP_VERSION, PluginEventEnvelope, WEBHOOK_RECEIVED};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::storage::WebhookWake;

use super::{
    ExecutionOrigin, OutboxOrigin, PluginHostError, PluginInstanceState, RegisteredPlugin,
    StaticPluginHost, now_ms,
};

/// A webhook admitted to the durable delivery ledger.
pub struct WebhookDelivery {
    instance_id: String,
    entry: String,
    pending: VecDeque<PluginEventEnvelope>,
    origin: OutboxOrigin,
    claim: Option<PluginEventEnvelope>,
    observed_claim: Option<PluginEventEnvelope>,
}

impl std::fmt::Debug for WebhookDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookDelivery")
            .field("instance_id", &self.instance_id)
            .field("event_id", &self.origin.source_event_id)
            .finish_non_exhaustive()
    }
}

impl WebhookDelivery {
    /// Dispatch using the latest published Host, including after plugin replacement.
    pub async fn deliver(
        &mut self,
        current_host: impl Fn() -> Result<Arc<StaticPluginHost>, PluginHostError>,
    ) -> Result<(), PluginHostError> {
        let snapshot = current_host()?;
        let plugin = snapshot
            .plugins
            .iter()
            .find(|plugin| plugin.instance_id == self.instance_id)
            .ok_or(PluginHostError::WebhookUnavailable)?;
        let generation = {
            let _lifecycle = plugin.lifecycle.lock().await;
            plugin
                .ready_generation()?
                .ok_or(PluginHostError::WebhookUnavailable)?
        };
        let _execution = plugin
            .execution
            .acquire(format!("webhook:{}", self.entry))
            .await?;
        if !plugin.is_ready_generation(generation)? {
            return Err(PluginHostError::WebhookBusy);
        }
        let host = current_host()?;
        if !host
            .plugins
            .iter()
            .any(|registered| Arc::ptr_eq(registered, plugin))
        {
            return Err(PluginHostError::WebhookBusy);
        }
        let origin = ExecutionOrigin::Recovered(&self.origin);
        while let Some(event) = self.pending.front() {
            let committed = match self.claim.as_ref().or(self.observed_claim.as_ref()) {
                Some(claim)
                    if host.store.reconcile_webhook_claim(
                        &self.instance_id,
                        claim,
                        now_ms(),
                    )? =>
                {
                    Some(claim)
                }
                _ => None,
            };
            let completions = if let Some(claim) = committed {
                host.recover_committed_delivery(plugin, origin, claim)?
            } else if !host.webhook_adapter_valid(event, &self.origin)
                || (event.event_type == WEBHOOK_RECEIVED
                    && !host.webhook_origin_valid(plugin, event, &self.origin))
                || plugin.priority_for(&event.event_type, None).is_none()
            {
                host.store
                    .retire_delivery(&self.instance_id, &event.event_id, now_ms())?;
                VecDeque::new()
            } else {
                let authority = host.resolve_delivery_authority(event, Some(plugin), origin)?;
                host.deliver_single_with_retry(
                    plugin,
                    origin,
                    event.clone(),
                    &authority,
                    Some(&mut self.claim),
                )
                .await?
                .1
            };
            self.claim = None;
            self.observed_claim = None;
            self.pending.pop_front();
            self.pending.extend(completions);
            if plugin.state()? == PluginInstanceState::Disabled {
                break;
            }
        }
        Ok(())
    }

    /// Release only this worker's uncommitted claim for durable recovery.
    pub fn defer(&self, host: &StaticPluginHost) -> Result<(), PluginHostError> {
        if let Some(claim) = &self.claim {
            host.store
                .reconcile_webhook_claim(&self.instance_id, claim, now_ms())?;
        }
        Ok(())
    }
}

impl StaticPluginHost {
    /// Returns a wake-up for a new or still-pending event.
    pub async fn enqueue_webhook(
        &self,
        instance_id: &str,
        hook_id: &str,
        adapter_id: &str,
        entry: &str,
        event_id: &str,
        body: &Value,
    ) -> Result<Option<WebhookDelivery>, PluginHostError> {
        let Some(plugin) = self
            .plugins
            .iter()
            .find(|plugin| plugin.instance_id == instance_id)
        else {
            return Err(PluginHostError::WebhookUnavailable);
        };
        let Some(adapter) = self.adapters.get(adapter_id) else {
            return Err(PluginHostError::WebhookUnavailable);
        };
        if !Self::declares_webhook(plugin, hook_id) {
            return Err(PluginHostError::WebhookUnavailable);
        }
        // Leave room for the persisted envelope and its payload wrapper in serde_json.
        if !within_depth(body, 120) {
            return Err(PluginHostError::WebhookBodyTooDeep);
        }
        let lifecycle = tokio::time::timeout(
            Duration::from_millis(250),
            Arc::clone(&plugin.lifecycle).lock_owned(),
        )
        .await
        .map_err(|_| PluginHostError::WebhookBusy)?;
        if plugin.state()? != PluginInstanceState::Ready {
            return Err(PluginHostError::WebhookUnavailable);
        }
        let now = now_ms();
        let envelope = PluginEventEnvelope {
            protocol_version: BPP_VERSION.to_owned(),
            event_id: event_id.to_owned(),
            delivery_id: Uuid::new_v4().to_string(),
            invocation_id: Uuid::new_v4().to_string(),
            occurred_at_ms: None,
            received_at_ms: now,
            adapter_id: adapter_id.to_owned(),
            event_type: WEBHOOK_RECEIVED.to_owned(),
            trace_id: None,
            payload: json!({"hook_id": hook_id, "entry": entry, "body": body}),
            extensions: Vec::new(),
        };
        let origin = OutboxOrigin {
            source_event_id: event_id.to_owned(),
            adapter_id: adapter_id.to_owned(),
            platform: Some(adapter.platform().to_owned()),
            reply_target: None,
            source_message_id: None,
            button_callback: false,
            webhook: true,
            qq_bot_mentioned: false,
            qq_command_mention: false,
        };
        let store = self.store.clone();
        let instance = instance_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let _lifecycle = lifecycle;
            let delivery = if store.enqueue_delivery(&instance, &envelope, &origin, now)? {
                Some(WebhookWake {
                    envelope,
                    origin,
                    claimed: false,
                })
            } else {
                store.pending_webhook(&instance, &envelope.event_id, now)?
            };
            // Dispatch takes the original entry's execution gate before it
            // reconciles the exact claim observed by an idempotent retry.
            Ok(delivery.map(
                |WebhookWake {
                     envelope,
                     origin,
                     claimed,
                 }| WebhookDelivery {
                    instance_id: instance,
                    entry: envelope.payload["entry"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    claim: None,
                    observed_claim: claimed.then(|| envelope.clone()),
                    pending: VecDeque::from([envelope]),
                    origin,
                },
            ))
        })
        .await
        .map_err(|_| PluginHostError::Invocation {
            plugin_id: instance_id.to_owned(),
            message: "webhook admission worker failed".to_owned(),
        })?
    }

    fn declares_webhook(plugin: &RegisteredPlugin, hook_id: &str) -> bool {
        plugin
            .manifest
            .webhooks
            .iter()
            .any(|hook| hook.id == hook_id)
            && plugin.priority_for(WEBHOOK_RECEIVED, None).is_some()
    }

    pub(super) fn webhook_origin_valid(
        &self,
        plugin: &RegisteredPlugin,
        envelope: &PluginEventEnvelope,
        origin: &OutboxOrigin,
    ) -> bool {
        self.webhook_adapter_valid(envelope, origin)
            && envelope.payload["hook_id"]
                .as_str()
                .is_some_and(|id| Self::declares_webhook(plugin, id))
    }

    pub(super) fn webhook_adapter_valid(
        &self,
        envelope: &PluginEventEnvelope,
        origin: &OutboxOrigin,
    ) -> bool {
        origin.adapter_id == envelope.adapter_id
            && self
                .adapters
                .get(&origin.adapter_id)
                .is_some_and(|adapter| origin.platform.as_deref() == Some(adapter.platform()))
    }
}

fn within_depth(value: &Value, remaining: usize) -> bool {
    match value {
        Value::Array(values) => {
            remaining > 0
                && values
                    .iter()
                    .all(|value| within_depth(value, remaining - 1))
        }
        Value::Object(values) => {
            remaining > 0
                && values
                    .values()
                    .all(|value| within_depth(value, remaining - 1))
        }
        _ => true,
    }
}
