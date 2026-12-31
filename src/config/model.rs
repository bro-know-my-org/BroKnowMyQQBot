//! Serializable application configuration model.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct BotConfig {
    /// The exact on-disk source used before environment overrides or setup edits.
    #[serde(skip)]
    pub(super) source: Option<super::ConfigSource>,
    pub(crate) commands: CommandsConfig,
    pub(crate) qq: QqConfig,
    pub(crate) onebot11: OneBot11Config,
    pub(crate) runtime: RuntimeConfig,
    pub(crate) management: ManagementConfig,
    pub(crate) webhooks: crate::webhooks::Config,
    pub(crate) plugins: PluginsConfig,
    pub(crate) logging: LoggingConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CommandsConfig {
    pub(crate) prefix: String,
}

impl Default for CommandsConfig {
    fn default() -> Self {
        Self {
            prefix: plugin_api::DEFAULT_COMMAND_PREFIX.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct QqConfig {
    pub(crate) enabled: bool,
    pub(crate) environment: String,
    pub(crate) transport: String,
    pub(crate) public_guild_messages: bool,
    pub(crate) private_guild_messages: bool,
    pub(crate) direct_messages: bool,
    pub(crate) extended_events: QqExtendedEvents,
    pub(crate) interaction_events: bool,
    pub(crate) forum_events: bool,
    pub(crate) audio_events: bool,
    pub(crate) open_forum_events: bool,
    pub(crate) audio_live_member_events: bool,
    pub(crate) check_only: bool,
    pub(crate) webhook: QqWebhookConfig,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) group_panels: Vec<crate::group_panels::Binding>,
}

impl Default for QqConfig {
    fn default() -> Self {
        Self {
            group_panels: Vec::new(),
            enabled: true,
            environment: "production".to_owned(),
            transport: "websocket".to_owned(),
            public_guild_messages: false,
            private_guild_messages: false,
            direct_messages: false,
            extended_events: QqExtendedEvents::default(),
            interaction_events: false,
            forum_events: false,
            audio_events: false,
            open_forum_events: false,
            audio_live_member_events: false,
            check_only: false,
            webhook: QqWebhookConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct QqExtendedEvents(pub(crate) bool);

impl QqExtendedEvents {
    pub(crate) const fn is_enabled(self) -> bool {
        self.0
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct OneBot11Config {
    pub(crate) enabled: bool,
    pub(crate) listen: String,
    pub(crate) allow_insecure_remote: bool,
    pub(crate) action_timeout_seconds: u64,
    pub(crate) max_message_bytes: usize,
    pub(crate) max_pending_actions: usize,
}

impl Default for OneBot11Config {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: "127.0.0.1:6700".to_owned(),
            allow_insecure_remote: false,
            action_timeout_seconds: 15,
            max_message_bytes: 1024 * 1024,
            max_pending_actions: 256,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct QqWebhookConfig {
    pub(crate) listen: String,
    pub(crate) path: String,
    pub(crate) timestamp_tolerance_seconds: u64,
    pub(crate) max_body_bytes: usize,
    pub(crate) max_request_concurrency: usize,
    pub(crate) request_timeout_seconds: u64,
}

impl Default for QqWebhookConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8080".to_owned(),
            path: "/callbacks/qq".to_owned(),
            timestamp_tolerance_seconds: 300,
            max_body_bytes: 1024 * 1024,
            max_request_concurrency: 64,
            request_timeout_seconds: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RuntimeConfig {
    pub(crate) queue_capacity: usize,
    pub(crate) event_concurrency: usize,
    pub(crate) handler_timeout_seconds: u64,
    pub(crate) shutdown_timeout_seconds: u64,
    pub(crate) dedup_capacity: usize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            queue_capacity: 32,
            event_concurrency: 32,
            handler_timeout_seconds: 30,
            shutdown_timeout_seconds: 20,
            dedup_capacity: 16_384,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ManagementConfig {
    pub(crate) enabled: bool,
    pub(crate) listen: String,
    pub(crate) auto_port: bool,
    pub(crate) auth: ManagementAuth,
    pub(crate) session_cookie_secure: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ManagementAuth {
    #[default]
    Token,
    None,
}

impl std::str::FromStr for ManagementAuth {
    type Err = &'static str;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "token" => Ok(Self::Token),
            "none" => Ok(Self::None),
            _ => Err("management auth must be token or none"),
        }
    }
}

impl Default for ManagementConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: "127.0.0.1:52743".to_owned(),
            auto_port: false,
            auth: ManagementAuth::Token,
            session_cookie_secure: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PluginsConfig {
    pub(crate) database: PathBuf,
    pub(crate) installations: Option<PathBuf>,
    pub(crate) marketplace_url: String,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            database: PathBuf::from("data/plugins.db"),
            installations: None,
            marketplace_url: crate::plugin_marketplace::DEFAULT_MARKETPLACE_URL.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct LoggingConfig {
    pub(crate) console: ConsoleLoggingConfig,
    pub(crate) files: FileLoggingConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ConsoleLoggingConfig {
    pub(crate) enabled: bool,
    pub(crate) language: String,
    pub(crate) ansi: bool,
    pub(crate) filter: String,
    pub(crate) message_content: bool,
}

impl Default for ConsoleLoggingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            language: "en".to_owned(),
            ansi: true,
            filter: "info".to_owned(),
            message_content: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FileLoggingConfig {
    pub(crate) enabled: bool,
    pub(crate) directory: PathBuf,
    pub(crate) filter: String,
    pub(crate) message_content: bool,
    pub(crate) zstd_level: i32,
    pub(crate) buffer_lines: usize,
    pub(crate) runtime_max_file_mb: u64,
    pub(crate) runtime_max_total_mb: u64,
    pub(crate) messages_max_file_mb: u64,
    pub(crate) messages_max_total_mb: u64,
}

impl Default for FileLoggingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            directory: PathBuf::from("logs"),
            filter: "debug".to_owned(),
            message_content: false,
            zstd_level: 3,
            buffer_lines: 8_192,
            runtime_max_file_mb: 64,
            runtime_max_total_mb: 512,
            messages_max_file_mb: 256,
            messages_max_total_mb: 2_048,
        }
    }
}
