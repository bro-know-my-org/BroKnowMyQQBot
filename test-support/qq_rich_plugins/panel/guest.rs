//! Rebuild here with cargo build --offline --locked --release --target wasm32-unknown-unknown
//! wasm-tools component new target/wasm32-unknown-unknown/release/bkm_panel_fixture.wasm | base64 -w0 > component.b64

wit_bindgen::generate!({
    path: "../../../crates/plugin-api/wit",
    world: "plugin",
});

use bkm::plugin::{queries, types::*};
use exports::bkm::plugin::{handler::Guest as Handler, lifecycle::Guest as Lifecycle};

struct Panel;

impl Lifecycle for Panel {
    fn validate_config(_: Vec<ConfigEntry>) -> Result<(), PluginError> {
        Ok(())
    }

    fn init(_: InitContext) -> Result<(), PluginError> {
        Ok(())
    }

    fn health() -> Result<HealthStatus, PluginError> {
        Ok(HealthStatus::Healthy)
    }

    fn migrate_state(_: u32, _: u32, _: Vec<StateEntry>) -> Result<MigrationOutput, PluginError> {
        Ok(MigrationOutput { state_ops: vec![] })
    }

    fn shutdown() -> Result<(), PluginError> {
        Ok(())
    }
}

impl Handler for Panel {
    fn on_event(event: EventEnvelope) -> Result<HandlerOutput, PluginError> {
        let mut output = HandlerOutput {
            disposition: Disposition::Ignore,
            commands: vec![],
            state_ops: vec![],
            diagnostics: vec![],
        };
        let Some(command) = queries::command_context() else {
            return Ok(output);
        };
        if !matches!(event.payload, EventPayload::MessageCreated(_)) || command.name != "查反馈"
        {
            return Ok(output);
        }
        let content = match queries::caller_authority().role {
            CallerRole::User => "需要 Bot 管理员权限".to_owned(),
            CallerRole::Admin | CallerRole::Owner => format!("反馈：{}", command.arguments),
        };
        output.disposition = Disposition::Continue;
        output.commands.push(Command {
            command_id: "reply".to_owned(),
            idempotency_key: None,
            deadline_ms: None,
            payload: CommandPayload::MessageReply(MessageReplyCommand { content }),
        });
        Ok(output)
    }
}

export!(Panel);
