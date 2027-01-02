//! Static BPP plugin runtime, lifecycle, dispatch, and command execution.

mod command;
mod management;
#[cfg(test)]
mod management_tests;
mod media;
mod observation;
#[cfg(test)]
mod observation_tests;
mod panel;
mod qq;
mod qq_callbacks;
mod qq_keyboard;
mod resources;
#[cfg(test)]
mod upgrade_tests;
mod validation;
mod webhook;

use management::LifecycleTransition;
pub use management::{PluginInstanceSnapshot, PluginInstanceStatus};
pub use resources::{PluginManagementLease, invoke_management};
pub use webhook::WebhookDelivery;

use command::{action_status_name, execute_context_command, failed_completion};
use validation::{
    event_extensions, event_scope, event_type, requested_capabilities, validate_config_schema,
    validate_output, validate_upgrade_commands,
};

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex as StdMutex, RwLock, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use bot_core::{
    Action, Adapter, AdapterError, Context, ContextError, Event, EventHandler, HandlerError,
    MessageTarget, SendMessageAction,
};
use futures_util::FutureExt;
use plugin_api::{
    ActionCompleted, ActionStatus, BPP_VERSION, BrowserRun, BrowserStep, CallerAuthority,
    CallerRole, CommandDeclaration, Disposition, ExtensionPayload, HandlerOutput, HealthStatus,
    HostQueries, HttpRequest, InitContext, MediaReply, MediaSend, PluginCommand, PluginError,
    PluginEventEnvelope, PluginManifest, RuntimeMode, ScheduleCancel, ScheduleCreate,
    ScheduleTriggered, StateOp, StateValue, StaticPlugin,
};
use serde_json::Value;
use thiserror::Error;
use tokio::{
    sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore},
    task::AbortHandle,
    time::{sleep, timeout},
};
use tracing::{Instrument, debug, error, info, warn};
use uuid::Uuid;

use crate::{
    AssetDigest, AssetStore, BrowserExecutionError, BrowserExecutor, CommitOptions,
    HttpExecutionError, HttpExecutor, PluginStore, SecureHttpExecutor, StoreError,
    UnavailableBrowserExecutor,
    storage::{DeliveryFailurePolicy, OutboxOrigin, PendingCommand, ScheduledTask},
};

const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_COMMANDS: usize = 32;
const MAX_STATE_OPS: usize = 128;
const MAX_ACTION_COMPLETION_CHAIN: usize = 64;
const MAX_SCHEDULE_AHEAD_MS: i64 = 366 * 24 * 60 * 60 * 1_000;
const MAX_CONFIG_SCHEMA_BYTES: usize = 256 * 1024;
const MAX_EVENT_EXTENSION_BYTES: usize = 256 * 1024;
const MAX_STATE_SCAN_ENTRIES: usize = 1024;
const MAX_COMMAND_DEADLINE_MS: u64 = 30_000;
const MAX_DELIVERY_ATTEMPTS: u32 = 3;
const CIRCUIT_BREAKER_FAILURES: u32 = 3;
const DELIVERY_RETRY_BASE_MS: u64 = 25;
const ACTION_COMPLETION_DEPTH_NAMESPACE: &str = "dev.bkm.host/action-completion-depth";
const ADMIN_STATE_PREFIX: &str = "admins/";
type ScheduleWorkers = HashMap<(String, String), AbortHandle>;

#[derive(Debug, Error)]
pub enum PluginHostError {
    #[error("webhook binding has no ready plugin or adapter")]
    WebhookUnavailable,
    #[error("webhook body is nested too deeply")]
    WebhookBodyTooDeep,
    #[error("webhook instance is changing configuration")]
    WebhookBusy,
    #[error("plugin manifest is invalid: {0}")]
    Manifest(String),
    #[error("plugin instance `{0}` is already registered")]
    DuplicateInstance(String),
    #[error("plugin command or alias `{0}` is already registered")]
    DuplicateCommand(String),
    #[error("authority provider {0:?} is already registered")]
    DuplicateAuthorityProvider(TrustedAuthorityProvider),
    #[error("plugin `{plugin_id}` configuration is invalid: {message}")]
    InvalidConfig { plugin_id: String, message: String },
    #[error("plugin `{plugin_id}` configuration schema is invalid: {message}")]
    InvalidConfigSchema { plugin_id: String, message: String },
    #[error("plugin `{plugin_id}` failed to initialize: {message}")]
    Init { plugin_id: String, message: String },
    #[error("plugin `{plugin_id}` invocation failed: {message}")]
    Invocation { plugin_id: String, message: String },
    #[error("plugin `{plugin_id}` invocation failed transiently: {message}")]
    TransientInvocation { plugin_id: String, message: String },
    #[error("plugin `{plugin_id}` guest trapped: {message}")]
    GuestTrap { plugin_id: String, message: String },
    #[error("plugin `{plugin_id}` exhausted a resource and trapped: {message}")]
    ResourceExhaustedTrap { plugin_id: String, message: String },
    #[error("plugin `{plugin_id}` invocation timed out")]
    Timeout { plugin_id: String },
    #[error("plugin `{plugin_id}` panicked during invocation")]
    Panic { plugin_id: String },
    #[error("plugin `{plugin_id}` returned invalid output: {message}")]
    InvalidOutput { plugin_id: String, message: String },
    #[error("plugin `{plugin_id}` state migration failed: {message}")]
    Migration { plugin_id: String, message: String },
    #[error("plugin `{plugin_id}` changed lifecycle generation while invocation was queued")]
    LifecycleChanged { plugin_id: String },
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Validates a plugin configuration without registering or initializing the plugin.
pub async fn validate_plugin_config(
    plugin: &dyn StaticPlugin,
    config: &BTreeMap<String, Value>,
) -> Result<(), PluginHostError> {
    let manifest = plugin.manifest();
    manifest
        .validate()
        .map_err(|error| PluginHostError::Manifest(error.to_string()))?;
    validate_config_schema(plugin, manifest.id.as_str(), config)?;
    supervised_validate_config(plugin, manifest, config).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginInstanceState {
    Ready,
    Draining,
    Disabled,
    Stopped,
}

/// Host-only capabilities available to trusted in-process static plugins.
///
/// These capabilities are deliberately outside BPP and are never derived from
/// a plugin Manifest or administrator grants. Callers must enumerate each
/// read-only platform Action that the trusted plugin may execute.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedPluginCapabilities {
    platform_queries: BTreeSet<TrustedPlatformQuery>,
    authority_provider: Option<TrustedAuthorityProvider>,
}

impl TrustedPluginCapabilities {
    #[must_use]
    pub fn with_platform_query(mut self, query: TrustedPlatformQuery) -> Self {
        self.platform_queries.insert(query);
        self
    }

    #[must_use]
    pub fn with_authority_provider(mut self, provider: TrustedAuthorityProvider) -> Self {
        self.authority_provider = Some(provider);
        self
    }
}

/// Host-trusted source of caller ownership and delegated administration data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustedAuthorityProvider {
    Administration,
}

/// Closed set of read-only platform Actions exposed to trusted static plugins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TrustedPlatformQuery {
    QqGuildApiPermissionList,
}

impl TrustedPlatformQuery {
    const fn action_name(self) -> &'static str {
        match self {
            Self::QqGuildApiPermissionList => "qq.guild.api-permission.list",
        }
    }

    const fn platform(self) -> &'static str {
        match self {
            Self::QqGuildApiPermissionList => "qq.official",
        }
    }
}

#[derive(Clone)]
pub struct StaticPluginHost {
    panels: Arc<panel::PanelCatalog>,
    command_prefix: Arc<RwLock<String>>,
    name: String,
    store: PluginStore,
    plugins: Vec<Arc<RegisteredPlugin>>,
    instances: BTreeSet<String>,
    command_names: BTreeSet<String>,
    http_executor: Arc<dyn HttpExecutor>,
    browser_executor: Arc<dyn BrowserExecutor>,
    assets: AssetStore,
    qq_callbacks: qq_callbacks::QqCallbacks,
    adapters: Arc<BTreeMap<String, Arc<dyn Adapter>>>,
    scheduled_tasks: Arc<StdMutex<ScheduleWorkers>>,
}

impl std::fmt::Debug for StaticPluginHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StaticPluginHost")
            .field("panels", &"shared catalog")
            .field("command_prefix", &self.command_prefix())
            .field("name", &self.name)
            .field("store", &self.store)
            .field("plugin_count", &self.plugins.len())
            .field("instances", &self.instances)
            .field("command_names", &self.command_names)
            .field("http_executor", &"configured")
            .field("browser_executor", &"configured")
            .field("assets", &"configured")
            .field("qq_callbacks", &"process-local")
            .field("adapter_count", &self.adapters.len())
            .field("scheduled_tasks", &"supervised")
            .finish()
    }
}

/// Restore a published migration before releasing the lifecycle/execution locks
/// if activation is cancelled. Guest reuse is handled by `LifecycleTransition`.
struct UpgradeStateRollback<'a> {
    store: &'a PluginStore,
    old: &'a RegisteredPlugin,
    snapshot: Option<&'a BTreeMap<String, StateValue>>,
}

impl UpgradeStateRollback<'_> {
    fn restore(&mut self) -> Result<(), PluginHostError> {
        let Some(snapshot) = self.snapshot.take() else {
            return Ok(());
        };
        if let Err(error) = self.store.replace_state(&self.old.instance_id, snapshot) {
            let disable_error = self.old.set_state(PluginInstanceState::Disabled).err();
            error!(instance_id = self.old.instance_id, %error, ?disable_error,
                "failed to restore plugin state after unsuccessful upgrade");
            return Err(error.into());
        }
        Ok(())
    }

    fn finish(mut self) {
        self.snapshot = None;
    }
}

impl Drop for UpgradeStateRollback<'_> {
    fn drop(&mut self) {
        // restore logs persistence failures and conservatively disables the old
        // instance; Drop cannot propagate the error to a cancelled caller.
        let _ = self.restore();
    }
}

impl StaticPluginHost {
    pub fn new(store: PluginStore) -> Self {
        Self {
            panels: Arc::default(),
            command_prefix: Arc::new(RwLock::new(plugin_api::DEFAULT_COMMAND_PREFIX.to_owned())),
            name: "plugin-host".to_owned(),
            store,
            plugins: Vec::new(),
            instances: BTreeSet::new(),
            command_names: BTreeSet::new(),
            http_executor: Arc::new(SecureHttpExecutor::default()),
            browser_executor: Arc::new(UnavailableBrowserExecutor),
            assets: AssetStore::default(),
            qq_callbacks: qq_callbacks::QqCallbacks::default(),
            adapters: Arc::new(BTreeMap::new()),
            scheduled_tasks: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    pub fn with_command_prefix(
        self,
        prefix: &str,
    ) -> Result<Self, plugin_api::InvalidCommandPrefix> {
        self.set_command_prefix(prefix)?;
        Ok(self)
    }

    /// Shared by Host clones; existing invocation snapshots remain unchanged.
    pub fn set_command_prefix(&self, prefix: &str) -> Result<(), plugin_api::InvalidCommandPrefix> {
        plugin_api::validate_command_prefix(prefix)?;
        let mut current = self
            .command_prefix
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *current != prefix {
            prefix.clone_into(&mut current);
            drop(current);
            self.panels.changed();
        }
        Ok(())
    }

    #[must_use]
    pub fn command_prefix(&self) -> String {
        self.command_prefix
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn with_http_executor(mut self, executor: Arc<dyn HttpExecutor>) -> Self {
        self.http_executor = executor;
        self
    }

    #[must_use]
    pub fn with_browser_executor(mut self, executor: Arc<dyn BrowserExecutor>) -> Self {
        self.browser_executor = executor;
        self
    }

    #[must_use]
    pub fn with_adapter(mut self, adapter: Arc<dyn Adapter>) -> Self {
        Arc::make_mut(&mut self.adapters).insert(adapter.id().to_string(), adapter);
        self
    }

    pub async fn register(
        &mut self,
        plugin: Arc<dyn StaticPlugin>,
        instance_id: impl Into<String>,
        config: BTreeMap<String, Value>,
        administrator_grants: BTreeSet<String>,
    ) -> Result<(), PluginHostError> {
        self.register_with_trusted_capabilities(
            plugin,
            instance_id,
            config,
            administrator_grants,
            TrustedPluginCapabilities::default(),
        )
        .await
    }

    async fn register_with_trusted_capabilities(
        &mut self,
        plugin: Arc<dyn StaticPlugin>,
        instance_id: impl Into<String>,
        config: BTreeMap<String, Value>,
        administrator_grants: BTreeSet<String>,
        trusted_capabilities: TrustedPluginCapabilities,
    ) -> Result<(), PluginHostError> {
        let instance_id = instance_id.into();
        let manifest = plugin.manifest().clone();
        manifest
            .validate()
            .map_err(|error| PluginHostError::Manifest(error.to_string()))?;
        if self.instances.contains(&instance_id) {
            return Err(PluginHostError::DuplicateInstance(instance_id));
        }
        self.validate_authority_provider_assignment(trusted_capabilities.authority_provider, None)?;
        for command in &manifest.commands {
            for name in std::iter::once(&command.name).chain(&command.aliases) {
                if self.command_names.contains(name) {
                    return Err(PluginHostError::DuplicateCommand(name.clone()));
                }
            }
        }

        validate_config_schema(plugin.as_ref(), &manifest.id.to_string(), &config)?;
        supervised_validate_config(plugin.as_ref(), &manifest, &config).await?;
        let granted_capabilities = requested_capabilities(&manifest)
            .intersection(&administrator_grants)
            .cloned()
            .collect::<BTreeSet<_>>();
        let execution = InvocationGate::new(&manifest);
        let registered = Arc::new(RegisteredPlugin {
            panels: Arc::clone(&self.panels),
            plugin,
            manifest,
            instance_id,
            config: StdMutex::new(config.clone()),
            granted_capabilities,
            trusted_platform_queries: trusted_capabilities.platform_queries,
            authority_provider: trusted_capabilities.authority_provider,
            execution,
            lifecycle: Arc::new(Mutex::new(())),
            state: StdMutex::new(LifecycleState {
                state: PluginInstanceState::Draining,
                generation: 0,
            }),
        });
        if self.store.circuit_open(&registered.instance_id)? {
            registered.set_state(PluginInstanceState::Disabled)?;
            warn!(
                plugin_id = %registered.manifest.id,
                instance_id = registered.instance_id,
                "registered plugin with an open persistent circuit"
            );
        } else {
            supervised_init(&registered, config).await?;
            self.recover_pending_commands(&registered)?;
            self.recover_pending_deliveries(&registered).await?;
            // Initial registration retains disabled instances for diagnostics.
            // Replayed commands still must not start workers before Ready.
            if registered.state()? != PluginInstanceState::Disabled {
                self.store.recover_schedules(&registered.instance_id)?;
                registered.set_state(PluginInstanceState::Ready)?;
                self.resume_pending_schedules(&registered)?;
            }
        }
        self.instances.insert(registered.instance_id.clone());
        for command in &registered.manifest.commands {
            self.command_names.insert(command.name.clone());
            self.command_names.extend(command.aliases.iter().cloned());
        }
        info!(plugin_id = %registered.manifest.id, instance_id = registered.instance_id, "registered plugin");
        self.panels.register(&registered);
        self.plugins.push(registered);
        Ok(())
    }

    pub async fn register_trusted(
        &mut self,
        plugin: Arc<dyn StaticPlugin>,
        instance_id: impl Into<String>,
        config: BTreeMap<String, Value>,
    ) -> Result<(), PluginHostError> {
        let grants = requested_capabilities(plugin.manifest());
        self.register(plugin, instance_id, config, grants).await
    }

    /// Registers trusted in-process code with explicitly enumerated Host-only
    /// capabilities that are unavailable to BPP and WASM plugins.
    pub async fn register_trusted_with_capabilities(
        &mut self,
        plugin: Arc<dyn StaticPlugin>,
        instance_id: impl Into<String>,
        config: BTreeMap<String, Value>,
        trusted_capabilities: TrustedPluginCapabilities,
    ) -> Result<(), PluginHostError> {
        let grants = requested_capabilities(plugin.manifest());
        self.register_with_trusted_capabilities(
            plugin,
            instance_id,
            config,
            grants,
            trusted_capabilities,
        )
        .await
    }

    pub async fn update_config(
        &self,
        instance_id: &str,
        config: BTreeMap<String, Value>,
    ) -> Result<(), PluginHostError> {
        let plugin = self
            .plugins
            .iter()
            .find(|plugin| plugin.instance_id == instance_id)
            .cloned()
            .ok_or_else(|| PluginHostError::Invocation {
                plugin_id: instance_id.to_owned(),
                message: "plugin instance is not registered".to_owned(),
            })?;
        let _lifecycle = plugin.lifecycle.lock().await;
        plugin.require_state(PluginInstanceState::Ready)?;
        let mut transition = LifecycleTransition::begin(self, &plugin)?;
        let _execution = plugin.execution.acquire_exclusive().await?;
        plugin.require_state(PluginInstanceState::Draining)?;
        self.pause_plugin_schedules(instance_id)?;
        let old_config = plugin.config_snapshot()?;
        let result = async {
        if let Err(error) = validate_config_schema(
            plugin.plugin.as_ref(),
            &plugin.manifest.id.to_string(),
            &config,
        ) {
            plugin.set_state(PluginInstanceState::Ready)?;
            return Err(error);
        }
        transition.hooks_started();
        if let Err(error) =
            supervised_validate_config(plugin.plugin.as_ref(), &plugin.manifest, &config).await
        {
            plugin.set_state(if lifecycle_error_is_poisoning(&error) {
                PluginInstanceState::Disabled
            } else {
                PluginInstanceState::Ready
            })?;
            return Err(error);
        }
        if let Err(error) = supervised_shutdown(&plugin).await {
            plugin.set_state(if lifecycle_error_is_poisoning(&error) {
                PluginInstanceState::Disabled
            } else {
                PluginInstanceState::Ready
            })?;
            return Err(error);
        }
        match supervised_init(&plugin, config.clone()).await {
            Ok(()) => {
                plugin.replace_config(config)?;
                self.assets.remove_instance(instance_id);
                plugin.set_state(PluginInstanceState::Ready)?;
                Ok(())
            }
            Err(update_error) if lifecycle_error_is_poisoning(&update_error) => {
                plugin.set_state(PluginInstanceState::Disabled)?;
                self.assets.remove_instance(instance_id);
                Err(update_error)
            }
            Err(update_error) => match supervised_init(&plugin, old_config).await {
                Ok(()) => {
                    plugin.set_state(PluginInstanceState::Ready)?;
                    Err(update_error)
                }
                Err(rollback_error) => {
                    plugin.set_state(PluginInstanceState::Disabled)?;
                    self.assets.remove_instance(instance_id);
                    Err(PluginHostError::Init {
                        plugin_id: plugin.manifest.id.to_string(),
                        message: format!(
                            "new configuration failed ({update_error}); rollback failed ({rollback_error})"
                        ),
                    })
                }
            },
        }
        }.await;
        if plugin.state()? == PluginInstanceState::Ready {
            if let Err(error) = self.resume_pending_schedules(&plugin) {
                plugin.set_state(PluginInstanceState::Disabled)?;
                return Err(error);
            }
        }
        transition.finish();
        result
    }

    pub fn instance_state(
        &self,
        instance_id: &str,
    ) -> Result<Option<PluginInstanceState>, PluginHostError> {
        self.plugins
            .iter()
            .find(|plugin| plugin.instance_id == instance_id)
            .map(|plugin| plugin.state())
            .transpose()
    }

    pub fn instance_manifest(&self, instance_id: &str) -> Option<&PluginManifest> {
        self.plugins
            .iter()
            .find(|plugin| plugin.instance_id == instance_id)
            .map(|plugin| &plugin.manifest)
    }

    /// Returns the command declarations from all currently registered plugin
    /// manifests in deterministic plugin registration order.
    pub fn command_declarations(&self) -> Result<Vec<CommandDeclaration>, PluginHostError> {
        let mut commands = Vec::new();
        for plugin in &self.plugins {
            if plugin.state()? == PluginInstanceState::Ready {
                commands.extend(plugin.manifest.commands.iter().cloned());
            }
        }
        Ok(commands)
    }

    fn validate_authority_provider_assignment(
        &self,
        provider: Option<TrustedAuthorityProvider>,
        replacing_index: Option<usize>,
    ) -> Result<(), PluginHostError> {
        let Some(provider) = provider else {
            return Ok(());
        };
        if self.plugins.iter().enumerate().any(|(index, plugin)| {
            Some(index) != replacing_index && plugin.authority_provider == Some(provider)
        }) {
            return Err(PluginHostError::DuplicateAuthorityProvider(provider));
        }
        Ok(())
    }

    pub async fn upgrade_trusted(
        &mut self,
        instance_id: &str,
        plugin: Arc<dyn StaticPlugin>,
        config: BTreeMap<String, Value>,
    ) -> Result<(), PluginHostError> {
        self.upgrade_trusted_with_capabilities(
            instance_id,
            plugin,
            config,
            TrustedPluginCapabilities::default(),
        )
        .await
    }

    /// Upgrades trusted in-process code while explicitly replacing its
    /// Host-only capabilities. Capabilities are never inherited implicitly.
    pub async fn upgrade_trusted_with_capabilities(
        &mut self,
        instance_id: &str,
        plugin: Arc<dyn StaticPlugin>,
        config: BTreeMap<String, Value>,
        trusted_capabilities: TrustedPluginCapabilities,
    ) -> Result<(), PluginHostError> {
        let grants = requested_capabilities(plugin.manifest());
        self.upgrade_with_trusted_capabilities(
            instance_id,
            plugin,
            config,
            grants,
            trusted_capabilities,
        )
        .await
    }

    pub async fn upgrade(
        &mut self,
        instance_id: &str,
        plugin: Arc<dyn StaticPlugin>,
        config: BTreeMap<String, Value>,
        administrator_grants: BTreeSet<String>,
    ) -> Result<(), PluginHostError> {
        self.upgrade_with_trusted_capabilities(
            instance_id,
            plugin,
            config,
            administrator_grants,
            TrustedPluginCapabilities::default(),
        )
        .await
    }

    #[allow(clippy::too_many_lines)]
    async fn upgrade_with_trusted_capabilities(
        &mut self,
        instance_id: &str,
        plugin: Arc<dyn StaticPlugin>,
        config: BTreeMap<String, Value>,
        administrator_grants: BTreeSet<String>,
        trusted_capabilities: TrustedPluginCapabilities,
    ) -> Result<(), PluginHostError> {
        let Some(index) = self
            .plugins
            .iter()
            .position(|registered| registered.instance_id == instance_id)
        else {
            return Err(PluginHostError::Invocation {
                plugin_id: instance_id.to_owned(),
                message: "plugin instance is not registered".to_owned(),
            });
        };
        let old = Arc::clone(&self.plugins[index]);
        let manifest = plugin.manifest().clone();
        manifest
            .validate()
            .map_err(|error| PluginHostError::Manifest(error.to_string()))?;
        if manifest.id != old.manifest.id {
            return Err(PluginHostError::Manifest(
                "an upgrade cannot change plugin ID".to_owned(),
            ));
        }
        if manifest.state_version < old.manifest.state_version {
            return Err(PluginHostError::Manifest(
                "an upgrade cannot decrease state_version".to_owned(),
            ));
        }
        self.validate_authority_provider_assignment(
            trusted_capabilities.authority_provider,
            Some(index),
        )?;
        validate_upgrade_commands(&self.plugins, index, &manifest)?;
        validate_config_schema(plugin.as_ref(), &manifest.id.to_string(), &config)?;
        supervised_validate_config(plugin.as_ref(), &manifest, &config).await?;
        let granted_capabilities = requested_capabilities(&manifest)
            .intersection(&administrator_grants)
            .cloned()
            .collect::<BTreeSet<_>>();
        let execution = InvocationGate::new(&manifest);
        let candidate = Arc::new(RegisteredPlugin {
            panels: Arc::clone(&self.panels),
            plugin,
            manifest,
            instance_id: instance_id.to_owned(),
            config: StdMutex::new(config.clone()),
            granted_capabilities,
            trusted_platform_queries: trusted_capabilities.platform_queries,
            authority_provider: trusted_capabilities.authority_provider,
            execution,
            lifecycle: Arc::clone(&old.lifecycle),
            state: StdMutex::new(LifecycleState {
                state: PluginInstanceState::Draining,
                generation: 0,
            }),
        });

        let _lifecycle = old.lifecycle.lock().await;
        old.require_state(PluginInstanceState::Ready)?;
        let mut transition = LifecycleTransition::begin(self, &old)?;
        let _execution = old.execution.acquire_exclusive().await?;
        old.require_state(PluginInstanceState::Draining)?;
        self.pause_plugin_schedules(instance_id)?;
        let old_config = old.config_snapshot()?;
        let old_state = self.store.snapshot(instance_id)?;
        transition.hooks_started();
        if let Err(error) = supervised_shutdown(&old).await {
            old.set_state(if lifecycle_error_is_poisoning(&error) {
                PluginInstanceState::Disabled
            } else {
                PluginInstanceState::Ready
            })?;
            if old.state()? == PluginInstanceState::Ready {
                self.resume_pending_schedules(&old)?;
            }
            transition.finish();
            return Err(error);
        }
        // Declared after the lock guards so cancellation restores persistent
        // state while the instance is still exclusively drained.
        let mut state_rollback = UpgradeStateRollback {
            store: &self.store,
            old: &old,
            snapshot: None,
        };
        let upgrade_result = async {
            if candidate.manifest.state_version != old.manifest.state_version {
                let operations = supervised_migration(
                    &candidate,
                    old.manifest.state_version,
                    candidate.manifest.state_version,
                    &old_state,
                )
                .await?;
                validate_output(
                    &candidate,
                    &HandlerOutput {
                        disposition: Disposition::Continue,
                        state_ops: operations.clone(),
                        commands: Vec::new(),
                        diagnostics: Vec::new(),
                    },
                    false,
                )?;
                self.store.commit(
                    instance_id,
                    &format!("migration-{}", Uuid::new_v4()),
                    &operations,
                    &[],
                    CommitOptions::new(candidate.manifest.permissions.storage_quota_bytes),
                )?;
                // No await separates publication from arming the rollback.
                state_rollback.snapshot = Some(&old_state);
            }
            supervised_activate(&candidate, config).await
        }
        .await;

        if let Err(error) = upgrade_result {
            let result = self
                .rollback_upgrade(&old, &mut state_rollback, old_config, error)
                .await;
            if old.state()? != PluginInstanceState::Draining {
                transition.finish();
            }
            return result;
        }

        candidate.set_state(PluginInstanceState::Ready)?;
        state_rollback.finish();
        self.plugins[index] = Arc::clone(&candidate);
        self.panels.replace(&old, &candidate);
        self.rebuild_command_names();
        self.assets.remove_instance(instance_id);
        if let Err(error) = self.resume_pending_schedules(&candidate) {
            candidate.set_state(PluginInstanceState::Disabled)?;
            return Err(error);
        }
        transition.finish();
        Ok(())
    }

    async fn rollback_upgrade(
        &self,
        old: &Arc<RegisteredPlugin>,
        state_rollback: &mut UpgradeStateRollback<'_>,
        old_config: BTreeMap<String, Value>,
        upgrade_error: PluginHostError,
    ) -> Result<(), PluginHostError> {
        state_rollback.restore()?;
        match supervised_init(old, old_config).await {
            Ok(()) => {
                old.set_state(PluginInstanceState::Ready)?;
                if let Err(error) = self.resume_pending_schedules(old) {
                    old.set_state(PluginInstanceState::Disabled)?;
                    return Err(error);
                }
                Err(upgrade_error)
            }
            Err(rollback_error) => {
                old.set_state(PluginInstanceState::Disabled)?;
                self.assets.remove_instance(&old.instance_id);
                Err(PluginHostError::Migration {
                    plugin_id: old.manifest.id.to_string(),
                    message: format!(
                        "upgrade failed ({upgrade_error}); old plugin restart failed ({rollback_error})"
                    ),
                })
            }
        }
    }

    async fn dispatch(&self, context: Context, event: &Event) -> Result<(), PluginHostError> {
        if let Event::ButtonInteraction(button) = event {
            return self.dispatch_button(&context, button).await;
        }
        let event_type = event_type(event);
        let scope = event_scope(event);
        let mut plugins = self
            .plugins
            .iter()
            .filter_map(|plugin| {
                plugin
                    .priority_for(event_type, scope)
                    .map(|priority| (priority, plugin))
            })
            .collect::<Vec<_>>();
        if plugins.is_empty() {
            return Ok(());
        }
        let envelope = Self::event_envelope(&context, event_type, event)?;
        plugins.sort_by_key(|(priority, plugin)| (*priority, plugin.manifest.id.clone()));

        for (_, plugin) in plugins {
            let result = async {
                let Some(generation) = plugin.ready_generation()? else {
                    return Ok(None);
                };
                let _execution = plugin
                    .execution
                    .acquire(event_partition_key(event, context.event_id().as_str()))
                    .await?;
                if !plugin.is_ready_generation(generation)? {
                    warn!(plugin_id = %plugin.manifest.id, "plugin lifecycle changed while invocation was queued");
                    return Ok(None);
                }
                let caller_authority = self.resolve_delivery_authority(
                    &envelope,
                    None,
                    ExecutionOrigin::Event(&context),
                )?;
                self.deliver_with_authority(
                    plugin,
                    ExecutionOrigin::Event(&context),
                    envelope.clone(),
                    caller_authority,
                )
                .await
                .map(Some)
            }
            .await;
            match result {
                Ok(Some(true)) => break,
                Ok(Some(false) | None) => {}
                Err(error) => error!(
                    plugin_id = %plugin.manifest.id,
                    instance_id = plugin.instance_id,
                    error_class = observation::host_error_class(&error),
                    "isolated plugin host delivery failure"
                ),
            }
        }
        Ok(())
    }

    fn event_envelope(
        context: &Context,
        event_type: &str,
        payload: &impl serde::Serialize,
    ) -> Result<PluginEventEnvelope, PluginHostError> {
        let invocation_id = Uuid::new_v4().to_string();
        let now = now_ms();
        Ok(PluginEventEnvelope {
            protocol_version: BPP_VERSION.to_owned(),
            event_id: context.event_id().to_string(),
            delivery_id: Uuid::new_v4().to_string(),
            invocation_id,
            occurred_at_ms: context.occurred_at_ms(),
            received_at_ms: now,
            adapter_id: context.adapter_id().to_string(),
            event_type: event_type.to_owned(),
            trace_id: None,
            payload: serde_json::to_value(payload).map_err(|error| {
                PluginHostError::Invocation {
                    plugin_id: "event-envelope".to_owned(),
                    message: error.to_string(),
                }
            })?,
            extensions: Vec::new(),
        })
    }

    async fn deliver_with_retry(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        origin: ExecutionOrigin<'_>,
        envelope: PluginEventEnvelope,
    ) -> Result<bool, PluginHostError> {
        let caller_authority = self.resolve_delivery_authority(&envelope, Some(plugin), origin)?;
        self.deliver_with_authority(plugin, origin, envelope, caller_authority)
            .await
    }

    async fn deliver_with_authority(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        origin: ExecutionOrigin<'_>,
        envelope: PluginEventEnvelope,
        caller_authority: CallerAuthority,
    ) -> Result<bool, PluginHostError> {
        let (stop, completions) = self
            .deliver_single_with_retry(plugin, origin, envelope, &caller_authority, None)
            .await?;
        if let Err(error) = self
            .deliver_action_completions(plugin, origin, completions, &caller_authority)
            .await
        {
            error!(
                plugin_id = %plugin.manifest.id,
                instance_id = plugin.instance_id,
                error_class = observation::host_error_class(&error),
                "action-completion delivery will be recovered later"
            );
        }
        Ok(stop)
    }

    async fn deliver_action_completions(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        origin: ExecutionOrigin<'_>,
        completions: VecDeque<PluginEventEnvelope>,
        caller_authority: &CallerAuthority,
    ) -> Result<(), PluginHostError> {
        let mut queue = completions;
        while let Some(envelope) = queue.pop_front() {
            let (_, nested) = self
                .deliver_single_with_retry(plugin, origin, envelope, caller_authority, None)
                .await?;
            queue.extend(nested);
            if plugin.state()? == PluginInstanceState::Disabled {
                break;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // Keep the delivery transaction and retry decisions together.
    async fn deliver_single_with_retry(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        origin: ExecutionOrigin<'_>,
        mut envelope: PluginEventEnvelope,
        caller_authority: &CallerAuthority,
        mut claim: Option<&mut Option<PluginEventEnvelope>>,
    ) -> Result<(bool, VecDeque<PluginEventEnvelope>), PluginHostError> {
        if matches!(origin, ExecutionOrigin::Recovered(saved)
            if saved.webhook && (!self.webhook_adapter_valid(&envelope, saved)
                || plugin.priority_for(&envelope.event_type, None).is_none()))
        {
            self.store
                .retire_delivery(&plugin.instance_id, &envelope.event_id, now_ms())?;
            return Ok((false, VecDeque::new()));
        }
        if self.store.circuit_open(&plugin.instance_id)? {
            plugin.set_state(PluginInstanceState::Disabled)?;
            self.assets.remove_instance(&plugin.instance_id);
            return Ok((false, VecDeque::new()));
        }
        let button_deadline = if envelope.event_type == plugin_api::QQ_BUTTON_CLICKED {
            let deadline = match origin {
                ExecutionOrigin::Event(context) => self.qq_callbacks.deadline(context),
                _ => None,
            };
            let Some(deadline) = deadline else {
                self.store
                    .retire_delivery(&plugin.instance_id, &envelope.event_id, now_ms())?;
                return Ok((false, VecDeque::new()));
            };
            Some(deadline)
        } else {
            None
        };
        loop {
            if button_deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
                self.store
                    .retire_delivery(&plugin.instance_id, &envelope.event_id, now_ms())?;
                return Ok((false, VecDeque::new()));
            }
            envelope.delivery_id = Uuid::new_v4().to_string();
            envelope.invocation_id = Uuid::new_v4().to_string();
            if !matches!(
                envelope.event_type.as_str(),
                "action.completed" | plugin_api::QQ_BUTTON_CLICKED
            ) {
                if let ExecutionOrigin::Event(context) = origin {
                    envelope.extensions = event_extensions(plugin, context)?;
                }
            }
            let refreshed_authority = if envelope.event_type == "message.created" {
                Some(self.resolve_delivery_authority(&envelope, Some(plugin), origin)?)
            } else {
                None
            };
            let caller_authority = refreshed_authority.as_ref().unwrap_or(caller_authority);
            let outbox_origin = origin.outbox_origin(&envelope.event_id);
            if self.reject_excessive_action_completion(plugin, &envelope, &outbox_origin)? {
                return Ok((false, VecDeque::new()));
            }
            let Some(delivery) = self.store.begin_delivery(
                &plugin.instance_id,
                &envelope,
                &outbox_origin,
                now_ms(),
            )?
            else {
                return Ok((false, VecDeque::new()));
            };
            if let Some(claim) = claim.as_deref_mut() {
                *claim = Some(delivery.envelope);
            }
            let span = observation::invocation_span(plugin, &envelope);
            let started = std::time::Instant::now();
            let result = async {
                let result = async {
                    let (output, declared_command, validated_images) = self
                        .invoke_envelope(
                            plugin,
                            &envelope,
                            caller_authority,
                            button_deadline,
                            qq::allows_command_mention(&outbox_origin, &envelope),
                        )
                        .await?;
                    let observation =
                        observation::OutputObservation::new(&output, declared_command);
                    let stop = output.disposition == Disposition::Stop;
                    let completions = self
                        .commit_and_execute(plugin, origin, &envelope, output, validated_images)
                        .await?;
                    observation.completed(started.elapsed());
                    Ok::<_, PluginHostError>((stop, completions))
                }
                .await;
                if let Err(error) = &result {
                    warn!(
                        record_kind = "plugin.failed",
                        plugin_id = %plugin.manifest.id,
                        instance_id = plugin.instance_id,
                        event_id = envelope.event_id,
                        invocation_id = envelope.invocation_id,
                        status = "failed",
                        error_class = observation::host_error_class(error),
                        elapsed_ms = observation::elapsed_ms(started.elapsed()),
                        "plugin invocation failed"
                    );
                }
                result
            }
            .instrument(span)
            .await;
            match result {
                Ok((stop, completions)) => {
                    let completion_envelopes = Self::prepare_action_completion_envelopes(
                        plugin,
                        origin,
                        completions,
                        action_completion_depth(&envelope),
                    )?;
                    let completed_at_ms = now_ms();
                    for completion in &completion_envelopes {
                        self.store.enqueue_delivery(
                            &plugin.instance_id,
                            completion,
                            &origin.outbox_origin(&completion.event_id),
                            completed_at_ms,
                        )?;
                    }
                    if !self.store.mark_delivery_succeeded(
                        &plugin.instance_id,
                        &envelope.event_id,
                        &envelope.delivery_id,
                        completed_at_ms,
                    )? {
                        return Ok((false, VecDeque::new()));
                    }
                    return Ok((stop, completion_envelopes));
                }
                Err(PluginHostError::Timeout { .. })
                    if button_deadline
                        .is_some_and(|deadline| deadline <= tokio::time::Instant::now()) =>
                {
                    self.store.retire_delivery(
                        &plugin.instance_id,
                        &envelope.event_id,
                        now_ms(),
                    )?;
                    return Ok((false, VecDeque::new()));
                }
                Err(PluginHostError::Store(error)) if claim.is_some() && error.is_transient() => {
                    return Err(error.into());
                }
                Err(error) => {
                    let Some(delay_ms) =
                        self.record_delivery_failure(plugin, &envelope, delivery.attempt, &error)?
                    else {
                        let recovered =
                            self.recover_committed_delivery(plugin, origin, &envelope)?;
                        return Ok((false, recovered));
                    };
                    let next_attempt =
                        tokio::time::Instant::now() + Duration::from_millis(delay_ms);
                    tokio::time::sleep_until(
                        button_deadline.map_or(next_attempt, |deadline| deadline.min(next_attempt)),
                    )
                    .await;
                }
            }
        }
    }

    fn reject_excessive_action_completion(
        &self,
        plugin: &RegisteredPlugin,
        envelope: &PluginEventEnvelope,
        outbox_origin: &OutboxOrigin,
    ) -> Result<bool, PluginHostError> {
        if envelope.event_type != "action.completed"
            || action_completion_depth(envelope) <= MAX_ACTION_COMPLETION_CHAIN
        {
            return Ok(false);
        }
        let now = now_ms();
        if let Some(delivery) =
            self.store
                .begin_delivery(&plugin.instance_id, envelope, outbox_origin, now)?
        {
            self.store.mark_delivery_failed(
                &plugin.instance_id,
                &envelope.event_id,
                &envelope.delivery_id,
                "action completion chain exceeded limit",
                DeliveryFailurePolicy {
                    error_class: "resource_exhausted",
                    next_attempt_ms: now,
                    max_attempts: delivery.attempt,
                    circuit_threshold: 1,
                    counts_toward_circuit: true,
                    now_ms: now,
                },
            )?;
        }
        error!(
            plugin_id = %plugin.manifest.id,
            instance_id = plugin.instance_id,
            "disabled plugin after action completion chain exceeded limit"
        );
        plugin.set_state(PluginInstanceState::Disabled)?;
        self.assets.remove_instance(&plugin.instance_id);
        Ok(true)
    }

    fn record_delivery_failure(
        &self,
        plugin: &RegisteredPlugin,
        envelope: &PluginEventEnvelope,
        attempt: u32,
        error: &PluginHostError,
    ) -> Result<Option<u64>, PluginHostError> {
        let retryable = delivery_error_retryable(error);
        let delay_ms = delivery_retry_delay_ms(attempt);
        let max_attempts = if retryable { MAX_DELIVERY_ATTEMPTS } else { 1 };
        let fatal_trap = matches!(
            error,
            PluginHostError::GuestTrap { .. } | PluginHostError::ResourceExhaustedTrap { .. }
        );
        let failure_time = now_ms();
        let failure = self.store.mark_delivery_failed(
            &plugin.instance_id,
            &envelope.event_id,
            &envelope.delivery_id,
            &error.to_string(),
            DeliveryFailurePolicy {
                error_class: observation::host_error_class(error),
                next_attempt_ms: failure_time
                    .saturating_add(i64::try_from(delay_ms).unwrap_or(i64::MAX)),
                max_attempts,
                circuit_threshold: if fatal_trap {
                    1
                } else if retryable {
                    CIRCUIT_BREAKER_FAILURES
                } else {
                    u32::MAX
                },
                counts_toward_circuit: fatal_trap || retryable,
                now_ms: failure_time,
            },
        )?;
        if !failure.updated {
            return Ok(None);
        }
        let dead_letter = failure.dead_letter;
        let circuit_open = failure.circuit_open;
        debug!(
            plugin_id = %plugin.manifest.id,
            instance_id = plugin.instance_id,
            event_id = envelope.event_id,
            attempt,
            dead_letter,
            circuit_open,
            error_class = observation::host_error_class(error),
            "isolated plugin delivery failure"
        );
        if fatal_trap || circuit_open {
            plugin.set_state(PluginInstanceState::Disabled)?;
            self.assets.remove_instance(&plugin.instance_id);
        }
        Ok((!dead_letter && !circuit_open && retryable).then_some(delay_ms))
    }

    fn prepare_action_completion_envelopes(
        plugin: &RegisteredPlugin,
        origin: ExecutionOrigin<'_>,
        completions: VecDeque<ActionCompleted>,
        parent_depth: usize,
    ) -> Result<VecDeque<PluginEventEnvelope>, PluginHostError> {
        if plugin.priority_for("action.completed", None).is_none() {
            return Ok(VecDeque::new());
        }
        completions
            .into_iter()
            .map(|completion| {
                Self::action_completion_envelope(origin, completion, parent_depth.saturating_add(1))
            })
            .collect()
    }

    fn recover_committed_delivery(
        &self,
        plugin: &RegisteredPlugin,
        origin: ExecutionOrigin<'_>,
        envelope: &PluginEventEnvelope,
    ) -> Result<VecDeque<PluginEventEnvelope>, PluginHostError> {
        for pending in self
            .store
            .pending_commands(&plugin.instance_id)?
            .into_iter()
            .filter(|pending| pending.invocation_id == envelope.invocation_id)
        {
            let completion = interrupted_completion(&pending);
            let persisted =
                serde_json::to_value(&completion).map_err(|error| PluginHostError::Invocation {
                    plugin_id: plugin.manifest.id.to_string(),
                    message: error.to_string(),
                })?;
            self.store.mark_command(
                &pending.instance_id,
                &pending.invocation_id,
                &pending.command.command_id,
                action_status_name(completion.status),
                &persisted,
            )?;
        }
        let mut recovered = VecDeque::new();
        for (_pending, completion, _) in self
            .store
            .committed_command_results(&plugin.instance_id)?
            .into_iter()
            .filter(|(pending, _, _)| pending.invocation_id == envelope.invocation_id)
        {
            let completions = Self::prepare_action_completion_envelopes(
                plugin,
                origin,
                VecDeque::from([completion]),
                action_completion_depth(envelope),
            )?;
            for completion in &completions {
                self.store.enqueue_delivery(
                    &plugin.instance_id,
                    completion,
                    &origin.outbox_origin(&completion.event_id),
                    now_ms(),
                )?;
            }
            recovered.extend(completions);
        }
        self.store.finalize_committed_delivery(
            &plugin.instance_id,
            &envelope.event_id,
            now_ms(),
        )?;
        Ok(recovered)
    }

    fn action_completion_envelope(
        origin: ExecutionOrigin<'_>,
        completion: ActionCompleted,
        depth: usize,
    ) -> Result<PluginEventEnvelope, PluginHostError> {
        let event_id = format!(
            "action/{}/{}",
            completion.source_invocation_id, completion.command_id
        );
        let now = now_ms();
        Ok(PluginEventEnvelope {
            protocol_version: BPP_VERSION.to_owned(),
            event_id,
            delivery_id: Uuid::new_v4().to_string(),
            invocation_id: Uuid::new_v4().to_string(),
            occurred_at_ms: Some(now),
            received_at_ms: now,
            adapter_id: origin.adapter_id().to_owned(),
            event_type: "action.completed".to_owned(),
            trace_id: None,
            payload: serde_json::to_value(completion).map_err(|error| {
                PluginHostError::Invocation {
                    plugin_id: "action-completed".to_owned(),
                    message: error.to_string(),
                }
            })?,
            extensions: vec![ExtensionPayload {
                namespace: ACTION_COMPLETION_DEPTH_NAMESPACE.to_owned(),
                schema_version: "1.0.0".to_owned(),
                content_type: "text/plain".to_owned(),
                data: depth.to_string().into_bytes(),
            }],
        })
    }

    async fn recover_pending_deliveries(
        &self,
        plugin: &Arc<RegisteredPlugin>,
    ) -> Result<(), PluginHostError> {
        self.store
            .requeue_running_deliveries(&plugin.instance_id, now_ms())?;
        let mut pending = self
            .store
            .pending_deliveries(&plugin.instance_id, i64::MAX)?;
        pending.sort_by_key(|delivery| (delivery.next_attempt_ms, delivery.event_id.clone()));
        for pending in pending {
            if pending.envelope.event_type == plugin_api::QQ_BUTTON_CLICKED
                || (pending.envelope.event_type == plugin_api::WEBHOOK_RECEIVED
                    && !self.webhook_origin_valid(plugin, &pending.envelope, &pending.origin))
            {
                self.store
                    .retire_delivery(&plugin.instance_id, &pending.event_id, now_ms())?;
                continue;
            }
            let recovery_wait_ms = u64::try_from(pending.next_attempt_ms.saturating_sub(now_ms()))
                .unwrap_or_default()
                .min(delivery_retry_delay_ms(pending.attempt.max(1)));
            if recovery_wait_ms > 0 {
                sleep(Duration::from_millis(recovery_wait_ms)).await;
            }
            let mut envelope = pending.envelope;
            envelope.delivery_id = Uuid::new_v4().to_string();
            envelope.invocation_id = Uuid::new_v4().to_string();
            self.deliver_with_retry(
                plugin,
                ExecutionOrigin::Recovered(&pending.origin),
                envelope,
            )
            .await?;
            if plugin.state()? == PluginInstanceState::Disabled {
                break;
            }
        }
        Ok(())
    }

    async fn invoke_envelope(
        &self,
        plugin: &RegisteredPlugin,
        envelope: &PluginEventEnvelope,
        caller_authority: &CallerAuthority,
        button_deadline: Option<tokio::time::Instant>,
        qq_bot_mentioned: bool,
    ) -> Result<(HandlerOutput, bool, BTreeMap<String, media::ValidatedImage>), PluginHostError>
    {
        let plugin_deadline = tokio::time::Instant::now() + plugin.manifest.timeout();
        let deadline =
            button_deadline.map_or(plugin_deadline, |deadline| deadline.min(plugin_deadline));
        let state = self.store.snapshot(&plugin.instance_id)?;
        let config = plugin.config_snapshot()?;
        let command_prefix = self.command_prefix();
        let command_context = parse_message_command(envelope, &command_prefix, qq_bot_mentioned);
        let declared_command = command_context.as_ref().is_some_and(|context| {
            plugin.manifest.commands.iter().any(|declaration| {
                declaration.name == context.name || declaration.aliases.contains(&context.name)
            })
        });
        if declared_command {
            if let Some(context) = &command_context {
                tracing::Span::current().record("command_name", context.name.as_str());
            }
        }
        let queries = InvocationQueries {
            command_declarations: self.command_declarations()?,
            command_prefix,
            command_context,
            config: &config,
            state: &state,
            granted_capabilities: &plugin.granted_capabilities,
            invocation_time_ms: envelope.received_at_ms,
            caller_authority,
        };
        let invocation =
            AssertUnwindSafe(plugin.plugin.on_event(envelope, &queries)).catch_unwind();
        debug!(
            record_kind = "plugin.invoked",
            status = "invoked",
            "plugin invoked"
        );
        let output = tokio::time::timeout_at(deadline, invocation)
            .await
            .map_err(|_| PluginHostError::Timeout {
                plugin_id: plugin.manifest.id.to_string(),
            })?
            .map_err(|_| PluginHostError::Panic {
                plugin_id: plugin.manifest.id.to_string(),
            })?
            .map_err(|error| match error {
                PluginError::GuestTrap(message) => PluginHostError::GuestTrap {
                    plugin_id: plugin.manifest.id.to_string(),
                    message,
                },
                PluginError::ResourceExhaustedTrap(message) => {
                    PluginHostError::ResourceExhaustedTrap {
                        plugin_id: plugin.manifest.id.to_string(),
                        message,
                    }
                }
                PluginError::Transient(message) => PluginHostError::TransientInvocation {
                    plugin_id: plugin.manifest.id.to_string(),
                    message,
                },
                error => PluginHostError::Invocation {
                    plugin_id: plugin.manifest.id.to_string(),
                    message: error.to_string(),
                },
            })?;
        let initial_click = envelope.event_type == plugin_api::QQ_BUTTON_CLICKED;
        validate_output(plugin, &output, initial_click)?;
        let validated_images = tokio::time::timeout_at(deadline, async {
            let mut images = BTreeMap::new();
            for command in &output.commands {
                if command.kind == "media.create" && !initial_click {
                    let image = media::validate_create_async(command.payload.clone())
                        .await
                        .map_err(|error| PluginHostError::InvalidOutput {
                            plugin_id: plugin.manifest.id.to_string(),
                            message: error.to_string(),
                        })?;
                    images.insert(command.command_id.clone(), image);
                }
            }
            Ok::<_, PluginHostError>(images)
        })
        .await
        .map_err(|_| PluginHostError::Timeout {
            plugin_id: plugin.manifest.id.to_string(),
        })??;
        if tokio::time::Instant::now() >= deadline {
            return Err(PluginHostError::Timeout {
                plugin_id: plugin.manifest.id.to_string(),
            });
        }
        Ok((output, declared_command, validated_images))
    }

    async fn commit_and_execute(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        origin: ExecutionOrigin<'_>,
        envelope: &PluginEventEnvelope,
        output: HandlerOutput,
        mut validated_images: BTreeMap<String, media::ValidatedImage>,
    ) -> Result<VecDeque<ActionCompleted>, PluginHostError> {
        let source_event_id = &envelope.event_id;
        let invocation_id = &envelope.invocation_id;
        let phase = match origin {
            ExecutionOrigin::Event(context) if context.button_interaction().is_some() => {
                qq::ButtonPhase::for_event(envelope)
            }
            _ => qq::ButtonPhase::Other,
        };
        let outbox_origin = origin.outbox_origin(source_event_id);
        let commands = self.store.commit(
            &plugin.instance_id,
            invocation_id,
            &output.state_ops,
            &output.commands,
            CommitOptions::new(plugin.manifest.permissions.storage_quota_bytes)
                .with_origin(&outbox_origin)
                .with_delivery(source_event_id, &envelope.delivery_id),
        )?;
        let mut completions = VecDeque::new();
        for command in commands {
            let image = validated_images.remove(&command.command_id);
            completions.push_back(
                self.execute_command(
                    plugin,
                    origin,
                    CommandSource {
                        event_id: source_event_id,
                        invocation_id,
                        phase,
                    },
                    command,
                    image,
                )
                .await?,
            );
        }
        Ok(completions)
    }

    async fn execute_command(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        origin: ExecutionOrigin<'_>,
        source: CommandSource<'_>,
        command: PluginCommand,
        validated_image: Option<media::ValidatedImage>,
    ) -> Result<ActionCompleted, PluginHostError> {
        let span =
            observation::action_span(plugin, source.event_id, source.invocation_id, &command);
        self.execute_command_observed(plugin, origin, source, command, validated_image)
            .instrument(span)
            .await
    }

    async fn execute_command_observed(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        origin: ExecutionOrigin<'_>,
        source: CommandSource<'_>,
        command: PluginCommand,
        validated_image: Option<media::ValidatedImage>,
    ) -> Result<ActionCompleted, PluginHostError> {
        let CommandSource {
            event_id: source_event_id,
            invocation_id,
            phase,
        } = source;
        let started = std::time::Instant::now();
        let execution = async {
            qq::validate_origin_command(origin, phase, &command.kind)?;
            match command.kind.as_str() {
                "schedule.create" | "schedule.cancel" => {
                    self.execute_schedule_command(plugin, origin, &command)
                }
                plugin_api::QQ_MARKDOWN_REPLY
                | plugin_api::QQ_MARKDOWN_SEND
                | plugin_api::QQ_BUTTON_ACK => {
                    self.execute_qq_command(plugin, origin, source_event_id, phase, &command)
                        .await
                }
                _ => {
                    execute_context_command(
                        origin,
                        source_event_id,
                        &command,
                        self.http_executor.as_ref(),
                        self.browser_executor.as_ref(),
                        &self.assets,
                        &plugin.instance_id,
                        &plugin.manifest,
                        &plugin.granted_capabilities,
                        &plugin.trusted_platform_queries,
                        &self.adapters,
                        validated_image,
                    )
                    .await
                }
            }
        };
        let result = if let Some(deadline_ms) = command.deadline_ms {
            timeout(Duration::from_millis(deadline_ms), execution)
                .await
                .ok()
        } else {
            Some(execution.await)
        };
        let completion = match result {
            None => ActionCompleted {
                source_event_id: source_event_id.to_owned(),
                source_invocation_id: invocation_id.to_owned(),
                command_id: command.command_id.clone(),
                kind: command.kind.clone(),
                status: ActionStatus::Unknown,
                retryable: false,
                result: None,
                error_code: Some("deadline_exceeded".to_owned()),
                error_message: Some("command execution exceeded its deadline".to_owned()),
            },
            Some(Ok(value)) => ActionCompleted {
                source_event_id: source_event_id.to_owned(),
                source_invocation_id: invocation_id.to_owned(),
                command_id: command.command_id.clone(),
                kind: command.kind.clone(),
                status: ActionStatus::Succeeded,
                retryable: false,
                result: Some(value),
                error_code: None,
                error_message: None,
            },
            Some(Err(error)) => failed_completion(source_event_id, invocation_id, &command, &error),
        };
        let persisted =
            serde_json::to_value(&completion).map_err(|error| PluginHostError::Invocation {
                plugin_id: plugin.manifest.id.to_string(),
                message: error.to_string(),
            })?;
        self.store.mark_command(
            &plugin.instance_id,
            invocation_id,
            &command.command_id,
            action_status_name(completion.status),
            &persisted,
        )?;
        observation::action_completed(plugin, &completion, started.elapsed());
        Ok(completion)
    }

    fn execute_schedule_command(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        origin: ExecutionOrigin<'_>,
        command: &PluginCommand,
    ) -> Result<Value, PluginError> {
        match command.kind.as_str() {
            "schedule.create" => {
                let create: ScheduleCreate = serde_json::from_value(command.payload.clone())
                    .map_err(|error| PluginError::Permanent(error.to_string()))?;
                let now = now_ms();
                if create.run_at_ms > now.saturating_add(MAX_SCHEDULE_AHEAD_MS) {
                    return Err(PluginError::Permanent(
                        "scheduled task is more than 366 days in the future".to_owned(),
                    ));
                }
                let task = ScheduledTask {
                    instance_id: plugin.instance_id.clone(),
                    task_id: create.task_id,
                    adapter_id: origin.adapter_id().to_owned(),
                    run_at_ms: create.run_at_ms,
                    payload: create.payload,
                };
                let created = self
                    .store
                    .create_schedule(&task, plugin.manifest.permissions.storage_quota_bytes)
                    .map_err(|error| PluginError::Permanent(error.to_string()))?;
                if created {
                    self.launch_schedule(plugin, &task)
                        .map_err(|error| PluginError::Permanent(error.to_string()))?;
                }
                Ok(serde_json::json!({
                    "created": created,
                    "task_id": task.task_id,
                    "run_at_ms": task.run_at_ms,
                }))
            }
            "schedule.cancel" => {
                let cancel: ScheduleCancel = serde_json::from_value(command.payload.clone())
                    .map_err(|error| PluginError::Permanent(error.to_string()))?;
                let task_id = cancel.task_id.clone();
                let cancelled = self
                    .store
                    .cancel_schedule(&plugin.instance_id, &cancel.task_id)
                    .map_err(|error| PluginError::Permanent(error.to_string()))?;
                if cancelled {
                    self.abort_schedule(&plugin.instance_id, &cancel.task_id)?;
                }
                Ok(serde_json::json!({"cancelled":cancelled,"task_id":task_id}))
            }
            _ => Err(PluginError::Permanent(
                "unsupported scheduler command".to_owned(),
            )),
        }
    }

    fn recover_pending_commands(
        &self,
        plugin: &Arc<RegisteredPlugin>,
    ) -> Result<(), PluginHostError> {
        for pending in self.store.pending_commands(&plugin.instance_id)? {
            let completion = interrupted_completion(&pending);
            let persisted =
                serde_json::to_value(&completion).map_err(|error| PluginHostError::Invocation {
                    plugin_id: plugin.manifest.id.to_string(),
                    message: error.to_string(),
                })?;
            self.store.mark_command(
                &pending.instance_id,
                &pending.invocation_id,
                &pending.command.command_id,
                action_status_name(completion.status),
                &persisted,
            )?;
        }
        for (pending, completion, parent_envelope) in
            self.store.committed_command_results(&plugin.instance_id)?
        {
            let origin = ExecutionOrigin::Recovered(&pending.origin);
            let completions = Self::prepare_action_completion_envelopes(
                plugin,
                origin,
                VecDeque::from([completion]),
                action_completion_depth(&parent_envelope),
            )?;
            for envelope in &completions {
                self.store.enqueue_delivery(
                    &plugin.instance_id,
                    envelope,
                    &origin.outbox_origin(&envelope.event_id),
                    now_ms(),
                )?;
            }
        }
        self.store
            .finalize_committed_deliveries(&plugin.instance_id, now_ms())?;
        Ok(())
    }

    fn resume_pending_schedules(
        &self,
        plugin: &Arc<RegisteredPlugin>,
    ) -> Result<(), PluginHostError> {
        let mut handles = self.schedule_handles()?;
        if plugin.state()? == PluginInstanceState::Ready {
            for task in self.store.pending_schedules(&plugin.instance_id)? {
                self.launch_schedule_locked(plugin, &task, &mut handles);
            }
        }
        Ok(())
    }

    fn schedule_handles(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, ScheduleWorkers>, PluginHostError> {
        self.scheduled_tasks
            .lock()
            .map_err(|_| PluginHostError::Invocation {
                plugin_id: "scheduler".to_owned(),
                message: "scheduler lock is poisoned".to_owned(),
            })
    }

    fn launch_schedule(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        task: &ScheduledTask,
    ) -> Result<(), PluginHostError> {
        let mut handles = self.schedule_handles()?;
        // Recovery and in-flight commands may persist work while Draining.
        // Activation/rollback will launch it after Ready has been published.
        if plugin.state()? == PluginInstanceState::Ready {
            self.launch_schedule_locked(plugin, task, &mut handles);
        }
        Ok(())
    }

    fn launch_schedule_locked(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        task: &ScheduledTask,
        handles: &mut ScheduleWorkers,
    ) {
        let key = (task.instance_id.clone(), task.task_id.clone());
        if handles.contains_key(&key) {
            return;
        }
        let host = self.clone();
        let plugin = Arc::clone(plugin);
        let task_for_worker = task.clone();
        let worker = tokio::spawn(async move {
            let worker_id = tokio::task::id();
            let delay_ms = task_for_worker.run_at_ms.saturating_sub(now_ms()).max(0);
            sleep(Duration::from_millis(
                u64::try_from(delay_ms).unwrap_or(u64::MAX),
            ))
            .await;
            let result = host
                .run_schedule_owned(&plugin, &task_for_worker, Some(worker_id))
                .await;
            if let Err(error) = &result {
                error!(instance_id = task_for_worker.instance_id, task_id = task_for_worker.task_id, error = %error, "scheduled plugin invocation failed");
            }
            if let Err(error) =
                host.retire_schedule(&plugin, &task_for_worker, worker_id, result.is_ok())
            {
                error!(instance_id = task_for_worker.instance_id, task_id = task_for_worker.task_id, %error, "failed to retire scheduled worker");
            }
        });
        handles.insert(key, worker.abort_handle());
    }

    fn retire_schedule(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        task: &ScheduledTask,
        worker_id: tokio::task::Id,
        run_succeeded: bool,
    ) -> Result<(), PluginHostError> {
        let mut handles = self.schedule_handles()?;
        let key = (task.instance_id.clone(), task.task_id.clone());
        if handles
            .get(&key)
            .is_none_or(|handle| handle.id() != worker_id)
        {
            return Ok(());
        }
        // Retirement and the rollback sweep use the same lock. If the sweep
        // saw our old handle, we take responsibility for its late requeue.
        handles.remove(&key);
        // Only successful lifecycle requeues need a handoff. Runtime/storage
        // failures retain their durable rows for explicit recovery or restart;
        // immediately retrying a failed claim can otherwise spin indefinitely.
        if run_succeeded && plugin.state()? == PluginInstanceState::Ready {
            if let Some(pending) = self
                .store
                .pending_schedule(&task.instance_id, &task.task_id)?
            {
                self.launch_schedule_locked(plugin, &pending, &mut handles);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    async fn run_schedule(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        task: &ScheduledTask,
    ) -> Result<(), PluginHostError> {
        self.run_schedule_owned(plugin, task, None).await
    }

    async fn run_schedule_owned(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        task: &ScheduledTask,
        worker_id: Option<tokio::task::Id>,
    ) -> Result<(), PluginHostError> {
        let key = (task.instance_id.clone(), task.task_id.clone());
        let owns_task = |handles: &ScheduleWorkers| {
            worker_id.is_none_or(|id| handles.get(&key).is_some_and(|handle| handle.id() == id))
        };
        {
            let handles = self.schedule_handles()?;
            if !owns_task(&handles) {
                return Ok(());
            }
            if !self
                .store
                .claim_schedule(&task.instance_id, &task.task_id)?
            {
                return Ok(());
            }
        }
        let result = async {
            let Some(generation) = plugin.ready_generation()? else {
                return Ok(false);
            };
            let _execution = plugin
                .execution
                .acquire(schedule_partition_key(task))
                .await?;
            self.fire_schedule(plugin, task, generation).await
        }
        .await;
        // An aborted worker must not overwrite a claim made by its replacement.
        let handles = self.schedule_handles()?;
        if !owns_task(&handles) {
            return Ok(());
        }
        // A runtime/storage failure may precede delivery persistence. Preserve
        // the claim for recovery instead of deleting potentially unhandled work.
        let invoked = result?;
        if invoked {
            self.store
                .finish_schedule(&task.instance_id, &task.task_id, "completed")?;
        } else {
            // No invocation started: retain only this task for the next resume.
            self.store
                .requeue_schedule(&task.instance_id, &task.task_id)?;
        }
        Ok(())
    }

    async fn fire_schedule(
        &self,
        plugin: &Arc<RegisteredPlugin>,
        task: &ScheduledTask,
        generation: u64,
    ) -> Result<bool, PluginHostError> {
        if !plugin.is_ready_generation(generation)? {
            return Ok(false);
        }
        if plugin.priority_for("schedule.triggered", None).is_none() {
            return Err(PluginHostError::InvalidOutput {
                plugin_id: plugin.manifest.id.to_string(),
                message: "plugin created a schedule without subscribing to schedule.triggered"
                    .to_owned(),
            });
        }
        let event_id = format!("schedule/{}/{}", task.instance_id, task.task_id);
        let now = now_ms();
        let envelope = PluginEventEnvelope {
            protocol_version: BPP_VERSION.to_owned(),
            event_id: event_id.clone(),
            delivery_id: Uuid::new_v4().to_string(),
            invocation_id: Uuid::new_v4().to_string(),
            occurred_at_ms: Some(task.run_at_ms),
            received_at_ms: now,
            adapter_id: task.adapter_id.clone(),
            event_type: "schedule.triggered".to_owned(),
            trace_id: None,
            payload: serde_json::to_value(ScheduleTriggered {
                task_id: task.task_id.clone(),
                scheduled_at_ms: task.run_at_ms,
                payload: task.payload.clone(),
            })
            .map_err(|error| PluginHostError::Invocation {
                plugin_id: plugin.manifest.id.to_string(),
                message: error.to_string(),
            })?,
            extensions: Vec::new(),
        };
        let origin = ExecutionOrigin::Scheduled {
            adapter_id: &task.adapter_id,
        };
        self.deliver_with_retry(plugin, origin, envelope)
            .await
            .map(|_| true)
    }

    fn abort_schedule(&self, instance_id: &str, task_id: &str) -> Result<(), PluginError> {
        let mut handles = self
            .scheduled_tasks
            .lock()
            .map_err(|_| PluginError::Transient("scheduler lock is poisoned".to_owned()))?;
        if let Some(handle) = handles.remove(&(instance_id.to_owned(), task_id.to_owned())) {
            handle.abort();
        }
        Ok(())
    }

    fn pause_plugin_schedules(&self, instance_id: &str) -> Result<(), PluginHostError> {
        let mut handles = self
            .scheduled_tasks
            .lock()
            .map_err(|_| PluginHostError::Invocation {
                plugin_id: instance_id.to_owned(),
                message: "scheduler lock is poisoned".to_owned(),
            })?;
        let keys = handles
            .keys()
            .filter(|(scheduled_instance, _)| scheduled_instance == instance_id)
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            if let Some(handle) = handles.remove(&key) {
                handle.abort();
            }
        }
        self.store.requeue_firing_schedules(instance_id)?;
        Ok(())
    }

    fn rebuild_command_names(&mut self) {
        self.command_names.clear();
        for plugin in &self.plugins {
            for command in &plugin.manifest.commands {
                self.command_names.insert(command.name.clone());
                self.command_names.extend(command.aliases.iter().cloned());
            }
        }
    }

    pub fn stop_schedulers(&self) -> Result<(), PluginHostError> {
        let mut handles = self
            .scheduled_tasks
            .lock()
            .map_err(|_| PluginHostError::Invocation {
                plugin_id: "scheduler".to_owned(),
                message: "scheduler lock is poisoned".to_owned(),
            })?;
        for (_, handle) in handles.drain() {
            handle.abort();
        }
        for plugin in &self.plugins {
            self.store.requeue_firing_schedules(&plugin.instance_id)?;
        }
        Ok(())
    }

    #[cfg(feature = "coverage-probes")]
    #[doc(hidden)]
    pub fn diagnostic_active_schedule_count(
        &self,
        instance_id: &str,
    ) -> Result<usize, PluginHostError> {
        let handles = self
            .scheduled_tasks
            .lock()
            .map_err(|_| PluginHostError::Invocation {
                plugin_id: instance_id.to_owned(),
                message: "scheduler lock is poisoned".to_owned(),
            })?;
        Ok(handles
            .keys()
            .filter(|(scheduled_instance, _)| scheduled_instance == instance_id)
            .count())
    }

    /// Drains all ready plugin instances, stops scheduled work, and invokes
    /// each plugin's bounded BPP shutdown lifecycle hook.
    pub async fn shutdown(&self) -> Result<(), PluginHostError> {
        struct Drain<'a>(&'a panel::PanelCatalog);
        impl Drop for Drain<'_> {
            fn drop(&mut self) {
                self.0.finish();
            }
        }

        self.panels.begin();
        let _drain = Drain(&self.panels);
        let mut first_error = None;
        for plugin in &self.plugins {
            if let Err(error) = self.set_instance_enabled(&plugin.instance_id, false).await {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
            self.assets.remove_instance(&plugin.instance_id);
        }
        self.panels.shutdown();
        first_error.map_or(Ok(()), Err)
    }

    fn resolve_delivery_authority(
        &self,
        envelope: &PluginEventEnvelope,
        current_plugin: Option<&RegisteredPlugin>,
        origin: ExecutionOrigin<'_>,
    ) -> Result<CallerAuthority, PluginHostError> {
        if let ExecutionOrigin::Recovered(original) = origin {
            let platform = original.platform.as_deref();
            if platform.is_none()
                || original.adapter_id != envelope.adapter_id
                || self
                    .adapters
                    .get(&original.adapter_id)
                    .is_none_or(|adapter| Some(adapter.platform()) != platform)
            {
                return Ok(CallerAuthority {
                    role: CallerRole::User,
                    platform: platform.unwrap_or("unknown").to_owned(),
                    subject_hint: None,
                });
            }
        }
        self.resolve_caller_authority(envelope, current_plugin)
    }

    fn resolve_caller_authority(
        &self,
        envelope: &PluginEventEnvelope,
        current_plugin: Option<&RegisteredPlugin>,
    ) -> Result<CallerAuthority, PluginHostError> {
        let platform = self.adapters.get(&envelope.adapter_id).map_or_else(
            || envelope.adapter_id.clone(),
            |adapter| adapter.platform().to_owned(),
        );
        if envelope.event_type != "message.created" {
            return Ok(CallerAuthority {
                role: CallerRole::User,
                platform,
                subject_hint: None,
            });
        }
        let Some(sender) = envelope
            .payload
            .pointer("/data/sender/id")
            .and_then(Value::as_str)
            .filter(|sender| {
                !sender.is_empty() && sender.len() <= 124 && !sender.chars().any(char::is_control)
            })
        else {
            return Ok(CallerAuthority {
                role: CallerRole::User,
                platform,
                subject_hint: None,
            });
        };
        if platform != "qq.official" {
            return Ok(CallerAuthority {
                role: CallerRole::User,
                platform,
                subject_hint: None,
            });
        }
        let administration = self
            .plugins
            .iter()
            .map(AsRef::as_ref)
            .find(|plugin| {
                plugin.authority_provider == Some(TrustedAuthorityProvider::Administration)
            })
            .or_else(|| {
                current_plugin.filter(|plugin| {
                    plugin.authority_provider == Some(TrustedAuthorityProvider::Administration)
                })
            });
        let owner = administration
            .map(RegisteredPlugin::config_snapshot)
            .transpose()?
            .as_ref()
            .and_then(|config| config.get("owners").and_then(Value::as_array))
            .is_some_and(|owners| owners.iter().any(|owner| owner.as_str() == Some(sender)));
        let role = if owner {
            CallerRole::Owner
        } else if let Some(administration) = administration {
            let key = delegated_admin_state_key(sender);
            if self
                .store
                .state_get(&administration.instance_id, &key)?
                .as_ref()
                .is_some_and(|value| value.value.as_slice() == sender.as_bytes())
            {
                CallerRole::Admin
            } else {
                CallerRole::User
            }
        } else {
            CallerRole::User
        };
        Ok(CallerAuthority {
            role,
            platform,
            subject_hint: None,
        })
    }
}

fn delegated_admin_state_key(sender: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut key = String::with_capacity(ADMIN_STATE_PREFIX.len() + sender.len() * 2);
    key.push_str(ADMIN_STATE_PREFIX);
    for byte in sender.bytes() {
        key.push(char::from(HEX[usize::from(byte >> 4)]));
        key.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    key
}

#[async_trait]
impl EventHandler for StaticPluginHost {
    fn name(&self) -> &str {
        &self.name
    }

    async fn handle(&self, context: Context, event: &Event) -> Result<(), HandlerError> {
        self.dispatch(context, event)
            .await
            .map_err(|error| HandlerError::Failed(error.to_string()))
    }
}

struct CommandSource<'a> {
    event_id: &'a str,
    invocation_id: &'a str,
    phase: qq::ButtonPhase,
}

#[derive(Clone, Copy)]
enum ExecutionOrigin<'a> {
    Event(&'a Context),
    Scheduled { adapter_id: &'a str },
    Recovered(&'a OutboxOrigin),
}

impl<'a> ExecutionOrigin<'a> {
    fn adapter_id(self) -> &'a str {
        match self {
            Self::Event(context) => context.adapter_id().as_str(),
            Self::Scheduled { adapter_id } => adapter_id,
            Self::Recovered(origin) => &origin.adapter_id,
        }
    }

    fn is_button_callback(self) -> bool {
        match self {
            Self::Event(context) => context.button_interaction().is_some(),
            Self::Recovered(origin) => origin.button_callback,
            Self::Scheduled { .. } => false,
        }
    }

    fn outbox_origin(self, source_event_id: &str) -> OutboxOrigin {
        match self {
            Self::Event(context) => OutboxOrigin {
                source_event_id: source_event_id.to_owned(),
                adapter_id: context.adapter_id().to_string(),
                platform: Some(context.platform().to_owned()),
                reply_target: context.reply_target().cloned(),
                source_message_id: context.source_message_id().map(str::to_owned),
                button_callback: context.button_interaction().is_some(),
                webhook: false,
                qq_bot_mentioned: false,
                qq_command_mention: qq::is_bot_mention(
                    context.platform(),
                    context.raw_event(),
                    context.reply_target(),
                ),
            },
            Self::Scheduled { adapter_id } => OutboxOrigin {
                source_event_id: source_event_id.to_owned(),
                adapter_id: adapter_id.to_owned(),
                platform: None,
                reply_target: None,
                source_message_id: None,
                button_callback: false,
                webhook: false,
                qq_bot_mentioned: false,
                qq_command_mention: false,
            },
            Self::Recovered(origin) => OutboxOrigin {
                source_event_id: source_event_id.to_owned(),
                ..origin.clone()
            },
        }
    }
}

fn parse_message_command(
    envelope: &PluginEventEnvelope,
    prefix: &str,
    qq_bot_mentioned: bool,
) -> Option<plugin_api::CommandContext> {
    if envelope.event_type != "message.created" {
        return None;
    }
    let text = envelope.payload.pointer("/data/text")?.as_str()?;
    let command_text = if qq_bot_mentioned {
        qq::command_text(text)
    } else {
        text
    };
    plugin_api::CommandContext::parse(prefix, command_text)
}

fn interrupted_completion(pending: &PendingCommand) -> ActionCompleted {
    ActionCompleted {
        source_event_id: pending.origin.source_event_id.clone(),
        source_invocation_id: pending.invocation_id.clone(),
        command_id: pending.command.command_id.clone(),
        kind: pending.command.kind.clone(),
        status: ActionStatus::Unknown,
        retryable: false,
        result: None,
        error_code: Some("interrupted_before_result".to_owned()),
        error_message: Some(
            "host restarted before the command result was durably recorded".to_owned(),
        ),
    }
}

struct InvocationGate {
    plugin_id: String,
    mode: RuntimeMode,
    max_concurrency: u32,
    permits: Arc<Semaphore>,
    partitions: StdMutex<HashMap<String, Weak<Mutex<()>>>>,
}

impl InvocationGate {
    fn new(manifest: &PluginManifest) -> Self {
        let max_concurrency = if manifest.runtime.mode == RuntimeMode::Serial {
            1
        } else {
            manifest.runtime.max_concurrency
        };
        Self {
            plugin_id: manifest.id.to_string(),
            mode: manifest.runtime.mode,
            max_concurrency,
            permits: Arc::new(Semaphore::new(
                usize::try_from(max_concurrency).unwrap_or(usize::MAX),
            )),
            partitions: StdMutex::new(HashMap::new()),
        }
    }

    async fn acquire(&self, partition_key: String) -> Result<InvocationGuard, PluginHostError> {
        let partition = if self.mode == RuntimeMode::Partitioned {
            let lock = {
                let mut partitions =
                    self.partitions
                        .lock()
                        .map_err(|_| PluginHostError::Invocation {
                            plugin_id: self.plugin_id.clone(),
                            message: "partition lock registry is poisoned".to_owned(),
                        })?;
                partitions.retain(|_, lock| lock.strong_count() > 0);
                if let Some(lock) = partitions.get(&partition_key).and_then(Weak::upgrade) {
                    lock
                } else {
                    let lock = Arc::new(Mutex::new(()));
                    partitions.insert(partition_key, Arc::downgrade(&lock));
                    lock
                }
            };
            Some(lock.lock_owned().await)
        } else {
            None
        };
        let permit = Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|_| PluginHostError::Invocation {
                plugin_id: self.plugin_id.clone(),
                message: "invocation semaphore is closed".to_owned(),
            })?;
        Ok(InvocationGuard {
            _partition: partition,
            _permit: permit,
        })
    }

    async fn acquire_exclusive(&self) -> Result<OwnedSemaphorePermit, PluginHostError> {
        Arc::clone(&self.permits)
            .acquire_many_owned(self.max_concurrency)
            .await
            .map_err(|_| PluginHostError::Invocation {
                plugin_id: self.plugin_id.clone(),
                message: "invocation semaphore is closed".to_owned(),
            })
    }
}

struct InvocationGuard {
    _partition: Option<OwnedMutexGuard<()>>,
    _permit: OwnedSemaphorePermit,
}

fn event_partition_key(event: &Event, fallback: &str) -> String {
    match event {
        Event::Message(message) => message_target_partition_key(&message.target),
        _ => format!("event:{fallback}"),
    }
}

fn schedule_partition_key(task: &ScheduledTask) -> String {
    task.payload
        .get("target")
        .cloned()
        .and_then(|target| serde_json::from_value::<MessageTarget>(target).ok())
        .map_or_else(
            || format!("schedule:{}", task.task_id),
            |target| message_target_partition_key(&target),
        )
}

fn message_target_partition_key(target: &MessageTarget) -> String {
    match target {
        MessageTarget::Group { group_id } => format!("group:{group_id}"),
        MessageTarget::Private { user_id } => format!("private:{user_id}"),
        MessageTarget::Channel { channel_id } => format!("channel:{channel_id}"),
        MessageTarget::GuildDirect { guild_id } => format!("guild-direct:{guild_id}"),
    }
}

struct RegisteredPlugin {
    panels: Arc<panel::PanelCatalog>,
    plugin: Arc<dyn StaticPlugin>,
    manifest: PluginManifest,
    instance_id: String,
    config: StdMutex<BTreeMap<String, Value>>,
    granted_capabilities: BTreeSet<String>,
    trusted_platform_queries: BTreeSet<TrustedPlatformQuery>,
    authority_provider: Option<TrustedAuthorityProvider>,
    execution: InvocationGate,
    // Shared by Host clones and upgrade candidates. Lifecycle hooks must never
    // overlap, even when both callers observed the same stopped/ready state.
    lifecycle: Arc<Mutex<()>>,
    state: StdMutex<LifecycleState>,
}

#[derive(Debug, Clone, Copy)]
struct LifecycleState {
    state: PluginInstanceState,
    generation: u64,
}

#[cfg(test)]
impl LifecycleState {
    const fn ready() -> Self {
        Self {
            state: PluginInstanceState::Ready,
            generation: 0,
        }
    }
}

impl RegisteredPlugin {
    fn config_snapshot(&self) -> Result<BTreeMap<String, Value>, PluginHostError> {
        self.config
            .lock()
            .map(|config| config.clone())
            .map_err(|_| PluginHostError::Invocation {
                plugin_id: self.manifest.id.to_string(),
                message: "plugin configuration lock is poisoned".to_owned(),
            })
    }

    fn replace_config(&self, config: BTreeMap<String, Value>) -> Result<(), PluginHostError> {
        *self
            .config
            .lock()
            .map_err(|_| PluginHostError::Invocation {
                plugin_id: self.manifest.id.to_string(),
                message: "plugin configuration lock is poisoned".to_owned(),
            })? = config;
        Ok(())
    }

    fn state(&self) -> Result<PluginInstanceState, PluginHostError> {
        self.state
            .lock()
            .map(|state| state.state)
            .map_err(|_| PluginHostError::Invocation {
                plugin_id: self.manifest.id.to_string(),
                message: "plugin lifecycle lock is poisoned".to_owned(),
            })
    }

    fn set_state(&self, state: PluginInstanceState) -> Result<(), PluginHostError> {
        let mut lifecycle = self.state.lock().map_err(|_| PluginHostError::Invocation {
            plugin_id: self.manifest.id.to_string(),
            message: "plugin lifecycle lock is poisoned".to_owned(),
        })?;
        if lifecycle.state == PluginInstanceState::Disabled
            && state != PluginInstanceState::Disabled
        {
            return Err(self.unexpected_state(PluginInstanceState::Disabled));
        }
        // Lifecycle transitions signal on entry and after commit/rollback.
        // A runtime circuit can also disable a Ready guest independently.
        let disabled =
            lifecycle.state == PluginInstanceState::Ready && state == PluginInstanceState::Disabled;
        lifecycle.state = state;
        drop(lifecycle);
        if disabled {
            self.panels.changed();
        }
        Ok(())
    }

    fn unexpected_state(&self, state: PluginInstanceState) -> PluginHostError {
        PluginHostError::Invocation {
            plugin_id: self.manifest.id.to_string(),
            message: format!(
                "plugin instance is {state:?}; disabled instances require recovery and a process restart"
            ),
        }
    }

    fn require_state(&self, expected: PluginInstanceState) -> Result<(), PluginHostError> {
        let actual = self.state()?;
        if actual != expected {
            return Err(self.unexpected_state(actual));
        }
        Ok(())
    }

    fn begin_draining(&self) -> Result<(), PluginHostError> {
        let mut lifecycle = self.state.lock().map_err(|_| PluginHostError::Invocation {
            plugin_id: self.manifest.id.to_string(),
            message: "plugin lifecycle lock is poisoned".to_owned(),
        })?;
        if lifecycle.state == PluginInstanceState::Disabled {
            return Err(self.unexpected_state(lifecycle.state));
        }
        lifecycle.state = PluginInstanceState::Draining;
        lifecycle.generation = lifecycle.generation.wrapping_add(1);
        Ok(())
    }

    fn ready_generation(&self) -> Result<Option<u64>, PluginHostError> {
        let lifecycle = self.state.lock().map_err(|_| PluginHostError::Invocation {
            plugin_id: self.manifest.id.to_string(),
            message: "plugin lifecycle lock is poisoned".to_owned(),
        })?;
        Ok((lifecycle.state == PluginInstanceState::Ready).then_some(lifecycle.generation))
    }

    fn is_ready_generation(&self, generation: u64) -> Result<bool, PluginHostError> {
        let lifecycle = self.state.lock().map_err(|_| PluginHostError::Invocation {
            plugin_id: self.manifest.id.to_string(),
            message: "plugin lifecycle lock is poisoned".to_owned(),
        })?;
        Ok(lifecycle.state == PluginInstanceState::Ready && lifecycle.generation == generation)
    }

    fn priority_for(&self, event_type: &str, scope: Option<&str>) -> Option<i32> {
        self.manifest
            .subscriptions
            .iter()
            .filter(|subscription| {
                subscription.event == event_type
                    && (subscription.scopes.is_empty()
                        || scope.is_some_and(|scope| subscription.scopes.contains(scope)))
            })
            .map(|subscription| subscription.priority)
            .min()
    }
}

struct InvocationQueries<'a> {
    command_declarations: Vec<CommandDeclaration>,
    command_prefix: String,
    command_context: Option<plugin_api::CommandContext>,
    config: &'a BTreeMap<String, Value>,
    state: &'a BTreeMap<String, StateValue>,
    granted_capabilities: &'a BTreeSet<String>,
    invocation_time_ms: i64,
    caller_authority: &'a CallerAuthority,
}

impl HostQueries for InvocationQueries<'_> {
    fn config_snapshot(&self) -> BTreeMap<String, Value> {
        self.config.clone()
    }
    fn command_declarations(&self) -> Option<Vec<CommandDeclaration>> {
        Some(self.command_declarations.clone())
    }
    fn command_prefix(&self) -> String {
        self.command_prefix.clone()
    }

    fn command_context(&self) -> Option<plugin_api::CommandContext> {
        self.command_context.clone()
    }
    fn config_get(&self, key: &str) -> Option<&Value> {
        self.config.get(key)
    }

    fn state_get(&self, key: &str) -> Option<&StateValue> {
        self.state.get(key)
    }

    fn state_scan(&self, prefix: &str, limit: usize) -> Vec<(&str, &StateValue)> {
        self.state
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .take(limit.min(MAX_STATE_SCAN_ENTRIES))
            .map(|(key, value)| (key.as_str(), value))
            .collect()
    }

    fn granted_capabilities(&self) -> &BTreeSet<String> {
        self.granted_capabilities
    }

    fn invocation_time_ms(&self) -> i64 {
        self.invocation_time_ms
    }

    fn caller_authority(&self) -> CallerAuthority {
        self.caller_authority.clone()
    }
}

async fn supervised_shutdown(plugin: &RegisteredPlugin) -> Result<(), PluginHostError> {
    let invocation = AssertUnwindSafe(plugin.plugin.shutdown()).catch_unwind();
    timeout(plugin.manifest.timeout(), invocation)
        .await
        .map_err(|_| PluginHostError::Timeout {
            plugin_id: plugin.manifest.id.to_string(),
        })?
        .map_err(|_| PluginHostError::Panic {
            plugin_id: plugin.manifest.id.to_string(),
        })?
        .map_err(|error| {
            preserve_guest_trap(plugin.manifest.id.as_str(), error, |message| {
                PluginHostError::Invocation {
                    plugin_id: plugin.manifest.id.to_string(),
                    message,
                }
            })
        })
}

async fn supervised_init(
    plugin: &RegisteredPlugin,
    config: BTreeMap<String, Value>,
) -> Result<(), PluginHostError> {
    let invocation = AssertUnwindSafe(plugin.plugin.init(InitContext {
        protocol_version: BPP_VERSION.to_owned(),
        plugin_id: plugin.manifest.id.clone(),
        instance_id: plugin.instance_id.clone(),
        granted_capabilities: plugin.granted_capabilities.clone(),
        config,
    }))
    .catch_unwind();
    timeout(plugin.manifest.timeout(), invocation)
        .await
        .map_err(|_| PluginHostError::Timeout {
            plugin_id: plugin.manifest.id.to_string(),
        })?
        .map_err(|_| PluginHostError::Panic {
            plugin_id: plugin.manifest.id.to_string(),
        })?
        .map_err(|error| {
            preserve_guest_trap(plugin.manifest.id.as_str(), error, |message| {
                PluginHostError::Init {
                    plugin_id: plugin.manifest.id.to_string(),
                    message,
                }
            })
        })
}

async fn supervised_validate_config(
    plugin: &dyn StaticPlugin,
    manifest: &PluginManifest,
    config: &BTreeMap<String, Value>,
) -> Result<(), PluginHostError> {
    let invocation = AssertUnwindSafe(plugin.validate_config(config)).catch_unwind();
    timeout(manifest.timeout(), invocation)
        .await
        .map_err(|_| PluginHostError::Timeout {
            plugin_id: manifest.id.to_string(),
        })?
        .map_err(|_| PluginHostError::Panic {
            plugin_id: manifest.id.to_string(),
        })?
        .map_err(|error| {
            preserve_guest_trap(manifest.id.as_str(), error, |message| {
                PluginHostError::InvalidConfig {
                    plugin_id: manifest.id.to_string(),
                    message,
                }
            })
        })
}

async fn supervised_migration(
    plugin: &RegisteredPlugin,
    from_version: u32,
    to_version: u32,
    state: &BTreeMap<String, StateValue>,
) -> Result<Vec<StateOp>, PluginHostError> {
    let invocation = AssertUnwindSafe(plugin.plugin.migrate_state(from_version, to_version, state))
        .catch_unwind();
    timeout(plugin.manifest.timeout(), invocation)
        .await
        .map_err(|_| PluginHostError::Timeout {
            plugin_id: plugin.manifest.id.to_string(),
        })?
        .map_err(|_| PluginHostError::Panic {
            plugin_id: plugin.manifest.id.to_string(),
        })?
        .map_err(|error| PluginHostError::Migration {
            plugin_id: plugin.manifest.id.to_string(),
            message: error.to_string(),
        })
}

async fn supervised_health(plugin: &RegisteredPlugin) -> Result<(), PluginHostError> {
    let invocation = AssertUnwindSafe(plugin.plugin.health()).catch_unwind();
    let health = timeout(plugin.manifest.timeout(), invocation)
        .await
        .map_err(|_| PluginHostError::Timeout {
            plugin_id: plugin.manifest.id.to_string(),
        })?
        .map_err(|_| PluginHostError::Panic {
            plugin_id: plugin.manifest.id.to_string(),
        })?
        .map_err(|error| {
            preserve_guest_trap(plugin.manifest.id.as_str(), error, |message| {
                PluginHostError::Invocation {
                    plugin_id: plugin.manifest.id.to_string(),
                    message,
                }
            })
        })?;
    if health == HealthStatus::Healthy {
        Ok(())
    } else {
        Err(PluginHostError::Invocation {
            plugin_id: plugin.manifest.id.to_string(),
            message: "plugin reported degraded health".to_owned(),
        })
    }
}

fn preserve_guest_trap(
    plugin_id: &str,
    error: PluginError,
    otherwise: impl FnOnce(String) -> PluginHostError,
) -> PluginHostError {
    match error {
        PluginError::GuestTrap(message) => PluginHostError::GuestTrap {
            plugin_id: plugin_id.to_owned(),
            message,
        },
        PluginError::ResourceExhaustedTrap(message) => PluginHostError::ResourceExhaustedTrap {
            plugin_id: plugin_id.to_owned(),
            message,
        },
        error => otherwise(error.to_string()),
    }
}

fn lifecycle_error_is_poisoning(error: &PluginHostError) -> bool {
    matches!(
        error,
        PluginHostError::GuestTrap { .. }
            | PluginHostError::ResourceExhaustedTrap { .. }
            | PluginHostError::Timeout { .. }
            | PluginHostError::Panic { .. }
    )
}

async fn supervised_activate(
    plugin: &RegisteredPlugin,
    config: BTreeMap<String, Value>,
) -> Result<(), PluginHostError> {
    supervised_init(plugin, config).await?;
    if let Err(error) = supervised_health(plugin).await {
        if !lifecycle_error_is_poisoning(&error) {
            if let Err(cleanup_error) = supervised_shutdown(plugin).await {
                warn!(plugin_id = %plugin.manifest.id, error = %cleanup_error,
                    "failed to shut down instance rejected by health check");
            }
        }
        return Err(error);
    }
    Ok(())
}

const fn delivery_error_retryable(error: &PluginHostError) -> bool {
    matches!(
        error,
        PluginHostError::TransientInvocation { .. }
            | PluginHostError::Timeout { .. }
            | PluginHostError::Panic { .. }
    )
}

fn action_completion_depth(envelope: &PluginEventEnvelope) -> usize {
    envelope
        .extensions
        .iter()
        .find(|extension| extension.namespace == ACTION_COMPLETION_DEPTH_NAMESPACE)
        .and_then(|extension| std::str::from_utf8(&extension.data).ok())
        .and_then(|depth| depth.parse().ok())
        .unwrap_or(0)
}

fn delivery_retry_delay_ms(attempt: u32) -> u64 {
    let exponent = attempt.saturating_sub(1).min(10);
    DELIVERY_RETRY_BASE_MS.saturating_mul(1_u64 << exponent)
}

fn now_ms() -> i64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::{
            Arc, Mutex as StdMutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use bot_core::{
        Action, ActionResult, Adapter, AdapterError, AdapterId, EventSender, MessageTarget,
        ShutdownSignal,
    };
    use builtin_plugins::{AdminPlugin, PingPlugin};
    use plugin_api::{
        BPP_VERSION, CallerAuthority, CallerRole, Disposition, ExtensionPayload, HandlerOutput,
        HostQueries, InitContext, PluginCommand, PluginError, PluginEventEnvelope, PluginManifest,
        StateOp, StaticPlugin,
    };
    use serde_json::{Value, json};

    use crate::{CommitOptions, OutboxOrigin, PluginStore};

    use super::{
        ACTION_COMPLETION_DEPTH_NAMESPACE, InvocationGate, LifecycleState, PluginHostError,
        RegisteredPlugin, StaticPluginHost, TrustedAuthorityProvider, TrustedPlatformQuery,
        TrustedPluginCapabilities, delegated_admin_state_key, validate_config_schema,
        validate_output, validate_plugin_config, validation::redact_sensitive_fields,
    };

    #[derive(Debug)]
    struct RecoveryAdapter {
        id: AdapterId,
    }

    #[async_trait::async_trait]
    impl Adapter for RecoveryAdapter {
        fn id(&self) -> &AdapterId {
            &self.id
        }

        fn platform(&self) -> &'static str {
            "qq.official"
        }

        async fn run(
            &self,
            _events: EventSender,
            _shutdown: ShutdownSignal,
        ) -> Result<(), AdapterError> {
            Ok(())
        }

        async fn execute(&self, _action: Action) -> Result<ActionResult, AdapterError> {
            Ok(ActionResult {
                message_id: None,
                raw: json!({}),
            })
        }
    }

    #[derive(Debug)]
    struct SchemaPlugin {
        manifest: PluginManifest,
        schema: Value,
    }

    #[derive(Debug)]
    struct FailingInitPlugin {
        manifest: PluginManifest,
    }

    #[derive(Debug)]
    struct CompletionRecoveryPlugin {
        manifest: PluginManifest,
        events: Arc<StdMutex<Vec<String>>>,
    }

    #[derive(Debug)]
    struct InitializationTrackingPlugin {
        manifest: PluginManifest,
        init_calls: Arc<AtomicUsize>,
        validation_calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl StaticPlugin for InitializationTrackingPlugin {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }

        async fn validate_config(
            &self,
            _config: &BTreeMap<String, Value>,
        ) -> Result<(), PluginError> {
            self.validation_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        async fn init(&self, _context: InitContext) -> Result<(), PluginError> {
            self.init_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        async fn on_event(
            &self,
            _event: &PluginEventEnvelope,
            _queries: &dyn HostQueries,
        ) -> Result<HandlerOutput, PluginError> {
            Ok(HandlerOutput::default())
        }
    }

    #[async_trait::async_trait]
    impl StaticPlugin for CompletionRecoveryPlugin {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }

        async fn on_event(
            &self,
            event: &PluginEventEnvelope,
            _queries: &dyn HostQueries,
        ) -> Result<HandlerOutput, PluginError> {
            self.events.lock().unwrap().push(event.event_type.clone());
            Ok(HandlerOutput::default())
        }
    }

    #[async_trait::async_trait]
    impl StaticPlugin for SchemaPlugin {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }

        fn config_schema(&self) -> Option<&Value> {
            Some(&self.schema)
        }

        async fn on_event(
            &self,
            _event: &PluginEventEnvelope,
            _queries: &dyn HostQueries,
        ) -> Result<HandlerOutput, PluginError> {
            Ok(HandlerOutput::default())
        }
    }

    #[async_trait::async_trait]
    impl StaticPlugin for FailingInitPlugin {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }

        async fn init(&self, _context: InitContext) -> Result<(), PluginError> {
            Err(PluginError::Permanent("candidate init failed".to_owned()))
        }

        async fn on_event(
            &self,
            _event: &PluginEventEnvelope,
            _queries: &dyn HostQueries,
        ) -> Result<HandlerOutput, PluginError> {
            Ok(HandlerOutput::default())
        }
    }

    fn schema_plugin(schema: Value) -> SchemaPlugin {
        SchemaPlugin {
            manifest: PingPlugin::default().manifest().clone(),
            schema,
        }
    }

    fn plugin_without_grants() -> RegisteredPlugin {
        let plugin = Arc::new(PingPlugin::default());
        let manifest = plugin.manifest().clone();
        let execution = InvocationGate::new(&manifest);
        RegisteredPlugin {
            panels: Arc::default(),
            manifest,
            plugin,
            instance_id: "dev.bkm.ping/test".to_owned(),
            config: StdMutex::new(BTreeMap::new()),
            granted_capabilities: BTreeSet::default(),
            trusted_platform_queries: BTreeSet::default(),
            authority_provider: None,
            execution,
            lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            state: StdMutex::new(LifecycleState::ready()),
        }
    }

    struct SlowImage(PluginManifest, bool);
    #[async_trait::async_trait]
    impl StaticPlugin for SlowImage {
        fn manifest(&self) -> &PluginManifest {
            &self.0
        }
        async fn on_event(
            &self,
            event: &PluginEventEnvelope,
            _: &dyn HostQueries,
        ) -> Result<HandlerOutput, PluginError> {
            use base64::Engine as _;
            use std::time::Duration;
            if self.1 {
                std::thread::sleep(Duration::from_millis(20));
                return Ok(HandlerOutput::default());
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
            let mut png = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(1, 1)
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            let mut commands = vec![PluginCommand {
                command_id: "image".into(),
                kind: "media.create".into(),
                idempotency_key: None,
                deadline_ms: None,
                payload: json!({"mime_type":"image/png","data_base64":base64::engine::general_purpose::STANDARD.encode(png.into_inner())}),
            }];
            if event.event_type == plugin_api::QQ_BUTTON_CLICKED {
                commands.push(PluginCommand::qq_button_ack(
                    "ack",
                    plugin_api::QqButtonAck::Success,
                ));
            }
            Ok(HandlerOutput {
                commands,
                ..HandlerOutput::default()
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn image_validation_shares_the_handler_deadline_when_decoder_is_busy() {
        use super::media;
        use std::time::Duration;
        let _slot = media::decoder_slots()
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let mut plugin = plugin_without_grants();
        plugin.manifest.protocol = ">=1.7,<2.0".into();
        plugin.manifest.runtime.timeout_ms = 100;
        plugin.manifest.permissions.actions.extend([
            "media.create".to_owned(),
            plugin_api::QQ_BUTTON_ACK.to_owned(),
        ]);
        plugin.granted_capabilities = plugin.manifest.requested_capabilities();
        plugin.plugin = Arc::new(SlowImage(plugin.manifest.clone(), false));
        let host = StaticPluginHost::new(PluginStore::in_memory().unwrap());
        let envelope = PluginEventEnvelope {
            protocol_version: plugin_api::BPP_VERSION.into(),
            event_id: "deadline".into(),
            delivery_id: "deadline".into(),
            invocation_id: "deadline".into(),
            occurred_at_ms: None,
            received_at_ms: 0,
            adapter_id: "mock".into(),
            event_type: "message.created".into(),
            trace_id: None,
            payload: Value::Null,
            extensions: vec![],
        };
        let started = tokio::time::Instant::now();
        let result = host
            .invoke_envelope(&plugin, &envelope, &CallerAuthority::default(), None, false)
            .await;
        assert!(matches!(result, Err(PluginHostError::Timeout { .. })));
        assert_eq!(started.elapsed(), Duration::from_millis(100));
        let callback = PluginEventEnvelope {
            event_type: plugin_api::QQ_BUTTON_CLICKED.to_owned(),
            ..envelope.clone()
        };
        let (output, _, images) = host
            .invoke_envelope(
                &plugin,
                &callback,
                &CallerAuthority::default(),
                Some(tokio::time::Instant::now() + Duration::from_millis(100)),
                false,
            )
            .await
            .unwrap();
        let kinds: Vec<_> = output
            .commands
            .iter()
            .map(|command| command.kind.as_str())
            .collect();
        assert_eq!(kinds, ["media.create", plugin_api::QQ_BUTTON_ACK]);
        assert_eq!(images.keys().next(), None);

        tokio::time::resume();
        plugin.manifest.runtime.timeout_ms = 1;
        plugin.plugin = Arc::new(SlowImage(plugin.manifest.clone(), true));
        let result = host
            .invoke_envelope(&plugin, &envelope, &CallerAuthority::default(), None, false)
            .await;
        assert!(matches!(result, Err(PluginHostError::Timeout { .. })));
    }

    #[tokio::test]
    async fn command_queries_keep_raw_messages_and_snapshot_shared_prefix() {
        struct Probe {
            manifest: PluginManifest,
            host: StaticPluginHost,
        }
        #[async_trait::async_trait]
        impl StaticPlugin for Probe {
            fn manifest(&self) -> &PluginManifest {
                &self.manifest
            }
            async fn on_event(
                &self,
                event: &PluginEventEnvelope,
                queries: &dyn HostQueries,
            ) -> Result<HandlerOutput, PluginError> {
                let prefix = queries.command_prefix();
                let command = queries.command_context();
                self.host.set_command_prefix("changed!").unwrap();
                assert_eq!(queries.command_prefix(), prefix);
                assert_eq!(queries.command_context(), command);
                let raw = event
                    .payload
                    .pointer("/data/text")
                    .and_then(Value::as_str)
                    .unwrap();
                if raw.starts_with("<@!") {
                    assert_eq!(raw, "<@!123> 喵!issue 第一行\n\n 第二行\n ");
                    assert_eq!(command.as_ref().unwrap().name, "issue");
                } else if event.event_type == "message.created" {
                    assert_eq!(command, plugin_api::CommandContext::parse(&prefix, raw));
                } else {
                    assert!(command.is_none());
                }
                if raw.starts_with('/') {
                    assert!(command.is_none());
                }
                if let Some(command) = command {
                    assert_eq!(command.arguments, "第一行\n\n 第二行\n ");
                }
                Ok(HandlerOutput::default())
            }
        }
        let mut host = StaticPluginHost::new(PluginStore::in_memory().unwrap())
            .with_command_prefix("喵!")
            .unwrap();
        host.register_trusted(
            Arc::new(Probe {
                manifest: PingPlugin::default().manifest().clone(),
                host: host.clone(),
            }),
            "probe",
            BTreeMap::new(),
        )
        .await
        .unwrap();
        let plugin = &host.plugins[0];
        for (event_type, text) in [
            ("message.created", "<@!123> 喵!issue 第一行\n\n 第二行\n "),
            ("message.created", "喵!echo 第一行\n\n 第二行\n "),
            ("message.created", "/echo 第一行\n\n 第二行\n "),
            ("action.completed", "喵!echo 第一行\n\n 第二行\n "),
        ] {
            host.set_command_prefix("喵!").unwrap();
            let envelope = PluginEventEnvelope {
                protocol_version: BPP_VERSION.to_owned(),
                event_id: "command-test".to_owned(),
                delivery_id: "delivery".to_owned(),
                invocation_id: "invocation".to_owned(),
                occurred_at_ms: None,
                received_at_ms: 0,
                adapter_id: "mock".to_owned(),
                event_type: event_type.to_owned(),
                trace_id: None,
                payload: json!({"type":"message", "data":{"text":text}}),
                extensions: Vec::new(),
            };
            host.invoke_envelope(
                plugin,
                &envelope,
                &CallerAuthority::default(),
                None,
                text.starts_with("<@!"),
            )
            .await
            .unwrap();
            assert_eq!(host.command_prefix(), "changed!");
            assert!(host.set_command_prefix(" ").is_err());
            assert_eq!(host.command_prefix(), "changed!");
        }
    }

    #[cfg(feature = "wasm")]
    #[tokio::test]
    async fn wasm_command_queries_reject_the_previous_prefix() {
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(
                include_str!("../../../../test-support/wasm-plugins/ping/commands.bkm-plugin.b64")
                    .trim(),
            )
            .unwrap();
        let wasm = Arc::new(
            crate::WasmPlugin::from_package(
                crate::ValidatedPluginPackage::from_bytes(&bytes).unwrap(),
            )
            .await
            .unwrap(),
        );
        let mut host = StaticPluginHost::new(PluginStore::in_memory().unwrap())
            .with_command_prefix("喵!")
            .unwrap();
        host.register_trusted(wasm.clone(), "wasm", BTreeMap::new())
            .await
            .unwrap();
        for (text, mentioned, matches) in [
            ("/echo body", false, false),
            ("喵!echo body", false, true),
            ("!!echo body", false, false),
            ("<@123> 喵!echo body", true, true),
            ("<@123> 喵!echo body", false, false),
        ] {
            let envelope = PluginEventEnvelope {
                protocol_version: BPP_VERSION.to_owned(),
                event_id: if mentioned {
                    "qq-at-command-test"
                } else {
                    "command-test"
                }
                .to_owned(),
                delivery_id: "delivery".to_owned(),
                invocation_id: "invocation".to_owned(),
                occurred_at_ms: None,
                received_at_ms: 0,
                adapter_id: "mock".to_owned(),
                event_type: "message.created".to_owned(),
                trace_id: None,
                payload: serde_json::to_value(bot_core::Event::Message(bot_core::CommonMessage {
                    message_id: "message".to_owned(),
                    target: MessageTarget::Group {
                        group_id: "group".to_owned(),
                    },
                    sender: bot_core::Sender {
                        id: "user".to_owned(),
                        display_name: None,
                    },
                    text: text.to_owned(),
                    segments: Vec::new(),
                    reply_to: None,
                }))
                .unwrap(),
                extensions: Vec::new(),
            };
            let (output, _, _) = host
                .invoke_envelope(
                    &host.plugins[0],
                    &envelope,
                    &CallerAuthority::default(),
                    None,
                    mentioned,
                )
                .await
                .unwrap();
            assert_eq!(!output.commands.is_empty(), matches);
        }
        wasm.health().await.unwrap();
        host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn help_discovers_commands_registered_and_stopped_after_initialization() {
        let mut host = StaticPluginHost::new(PluginStore::in_memory().unwrap())
            .with_command_prefix("喵!")
            .unwrap();
        host.register_trusted(
            Arc::new(builtin_plugins::HelpPlugin::with_commands([])),
            "help",
            BTreeMap::new(),
        )
        .await
        .unwrap();
        host.register_trusted(Arc::new(PingPlugin::default()), "ping", BTreeMap::new())
            .await
            .unwrap();
        let envelope = PluginEventEnvelope {
            protocol_version: BPP_VERSION.to_owned(),
            event_id: "help-test".to_owned(),
            delivery_id: "delivery".to_owned(),
            invocation_id: "invocation".to_owned(),
            occurred_at_ms: None,
            received_at_ms: 0,
            adapter_id: "mock".to_owned(),
            event_type: "message.created".to_owned(),
            trace_id: None,
            payload: json!({"type":"message", "data":{"text":"喵!help"}}),
            extensions: Vec::new(),
        };
        for enabled in [true, false, true] {
            host.set_instance_enabled("ping", enabled).await.unwrap();
            let (output, _, _) = host
                .invoke_envelope(
                    &host.plugins[0],
                    &envelope,
                    &CallerAuthority::default(),
                    None,
                    false,
                )
                .await
                .unwrap();
            let content = output.commands[0].payload["content"].as_str().unwrap();
            assert!(content.contains("喵!help"));
            assert_eq!(content.contains("喵!ping"), enabled);
            assert!(!content.contains("/ping"));
        }
    }

    #[test]
    fn config_schema_accepts_internal_references_and_rejects_invalid_config() {
        let plugin = schema_plugin(json!({
            "$defs": {
                "prefix": { "type": "string", "minLength": 1 }
            },
            "type": "object",
            "properties": {
                "prefix": { "$ref": "#/$defs/prefix" }
            },
            "required": ["prefix"]
        }));
        validate_config_schema(
            &plugin,
            "dev.bkm.schema/test",
            &BTreeMap::from([("prefix".to_owned(), json!("ok"))]),
        )
        .unwrap();

        let error = validate_config_schema(
            &plugin,
            "dev.bkm.schema/test",
            &BTreeMap::from([("prefix".to_owned(), json!(42))]),
        )
        .unwrap_err();
        assert!(matches!(error, PluginHostError::InvalidConfig { .. }));
    }

    #[test]
    fn config_schema_rejects_external_references_and_invalid_schemas() {
        let external = schema_plugin(json!({ "$ref": "https://example.com/schema.json" }));
        let error =
            validate_config_schema(&external, "dev.bkm.schema/test", &BTreeMap::new()).unwrap_err();
        assert!(matches!(
            error,
            PluginHostError::InvalidConfigSchema { message, .. }
                if message.contains("external schema reference")
        ));

        let invalid = schema_plugin(json!({ "type": 42 }));
        let error =
            validate_config_schema(&invalid, "dev.bkm.schema/test", &BTreeMap::new()).unwrap_err();
        assert!(matches!(error, PluginHostError::InvalidConfigSchema { .. }));
    }

    #[tokio::test]
    async fn standalone_config_validation_calls_validation_without_initializing_the_plugin() {
        let init_calls = Arc::new(AtomicUsize::new(0));
        let validation_calls = Arc::new(AtomicUsize::new(0));
        let plugin = InitializationTrackingPlugin {
            manifest: PingPlugin::default().manifest().clone(),
            init_calls: init_calls.clone(),
            validation_calls: validation_calls.clone(),
        };

        validate_plugin_config(&plugin, &BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(validation_calls.load(Ordering::Relaxed), 1);
        assert_eq!(init_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn raw_event_extension_redacts_sensitive_fields_recursively() {
        let mut raw = json!({
            "authorization": "top-level",
            "nested": [{"client_secret": "nested"}],
            "content": "preserved"
        });
        redact_sensitive_fields(&mut raw);
        assert_eq!(raw["authorization"], "[REDACTED]");
        assert_eq!(raw["nested"][0]["client_secret"], "[REDACTED]");
        assert_eq!(raw["content"], "preserved");
    }

    fn reply_output(disposition: Disposition) -> HandlerOutput {
        HandlerOutput {
            disposition,
            state_ops: Vec::new(),
            commands: vec![PluginCommand {
                command_id: "reply".to_owned(),
                kind: "message.reply".to_owned(),
                idempotency_key: None,
                deadline_ms: None,
                payload: json!({"content":"pong"}),
            }],
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn transfers_require_base_grant_and_share_upload_response_budget() {
        let mut plugin = plugin_without_grants();
        let mut output = reply_output(Disposition::Continue);
        plugin
            .granted_capabilities
            .extend(["http.download".into(), "http.upload".into()]);
        for kind in ["http.download", "http.upload"] {
            output.commands[0].kind = kind.into();
            assert!(
                validate_output(&plugin, &output, false)
                    .unwrap_err()
                    .to_string()
                    .contains("http.request")
            );
        }
        plugin.granted_capabilities.insert("http.request".into());
        output.commands[0].payload = json!({"asset_id":"a","url":"https://example.com","timeout_ms":1000,"max_response_bytes":70_000});
        validate_output(&plugin, &output, false).unwrap();
        output.commands[0].payload["headers"] = json!({"Content-Type":"a","content-type":"b"});
        assert!(
            validate_output(&plugin, &output, false)
                .unwrap_err()
                .to_string()
                .contains("duplicate HTTP")
        );
        output.commands[0].payload["headers"] = json!({});
        let mut second = output.commands[0].clone();
        second.command_id = "second".into();
        output.commands.push(second);
        assert!(
            validate_output(&plugin, &output, false)
                .unwrap_err()
                .to_string()
                .contains("aggregate")
        );
    }

    #[test]
    fn rejects_ungranted_capability() {
        let error = validate_output(
            &plugin_without_grants(),
            &reply_output(Disposition::Continue),
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("not granted"));
    }

    #[test]
    fn trusted_platform_queries_are_allowlisted_outside_the_bpp_baseline() {
        let output = HandlerOutput {
            disposition: Disposition::Continue,
            state_ops: Vec::new(),
            commands: vec![PluginCommand {
                command_id: "permissions".to_owned(),
                kind: "qq.guild.api-permission.list".to_owned(),
                idempotency_key: None,
                deadline_ms: None,
                payload: json!({"guild_id":"guild-id"}),
            }],
            diagnostics: Vec::new(),
        };
        let error = validate_output(&plugin_without_grants(), &output, false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not part of the supported BPP baseline")
        );

        let mut plugin = plugin_without_grants();
        plugin
            .trusted_platform_queries
            .insert(TrustedPlatformQuery::QqGuildApiPermissionList);
        validate_output(&plugin, &output, false).unwrap();
    }

    #[tokio::test]
    async fn trusted_upgrade_capabilities_are_replaced_revoked_and_rolled_back() {
        let query = TrustedPlatformQuery::QqGuildApiPermissionList;
        let capabilities = TrustedPluginCapabilities::default()
            .with_platform_query(query)
            .with_authority_provider(TrustedAuthorityProvider::Administration);
        let mut host = StaticPluginHost::new(PluginStore::in_memory().unwrap());
        host.register_trusted_with_capabilities(
            Arc::new(PingPlugin::default()),
            "dev.bkm.ping/upgrade-capabilities",
            BTreeMap::new(),
            capabilities.clone(),
        )
        .await
        .unwrap();

        host.upgrade_trusted_with_capabilities(
            "dev.bkm.ping/upgrade-capabilities",
            Arc::new(PingPlugin::default()),
            BTreeMap::new(),
            capabilities.clone(),
        )
        .await
        .unwrap();
        assert!(host.plugins[0].trusted_platform_queries.contains(&query));
        assert_eq!(
            host.plugins[0].authority_provider,
            Some(TrustedAuthorityProvider::Administration)
        );

        host.upgrade_trusted(
            "dev.bkm.ping/upgrade-capabilities",
            Arc::new(PingPlugin::default()),
            BTreeMap::new(),
        )
        .await
        .unwrap();
        assert!(host.plugins[0].trusted_platform_queries.is_empty());
        assert_eq!(host.plugins[0].authority_provider, None);

        host.upgrade_trusted_with_capabilities(
            "dev.bkm.ping/upgrade-capabilities",
            Arc::new(PingPlugin::default()),
            BTreeMap::new(),
            capabilities.clone(),
        )
        .await
        .unwrap();
        let failing = FailingInitPlugin {
            manifest: PingPlugin::default().manifest().clone(),
        };
        assert!(
            host.upgrade_trusted_with_capabilities(
                "dev.bkm.ping/upgrade-capabilities",
                Arc::new(failing),
                BTreeMap::new(),
                TrustedPluginCapabilities::default(),
            )
            .await
            .is_err()
        );
        assert!(host.plugins[0].trusted_platform_queries.contains(&query));
        assert_eq!(
            host.plugins[0].authority_provider,
            Some(TrustedAuthorityProvider::Administration)
        );
    }

    #[tokio::test]
    async fn rejects_duplicate_authority_providers_on_registration_and_upgrade() {
        let administration = TrustedPluginCapabilities::default()
            .with_authority_provider(TrustedAuthorityProvider::Administration);
        let mut host = StaticPluginHost::new(PluginStore::in_memory().unwrap());
        host.register_trusted_with_capabilities(
            Arc::new(AdminPlugin::default()),
            "dev.bkm.admin/authority-primary",
            BTreeMap::from([("owners".to_owned(), json!(["owner-id"]))]),
            administration.clone(),
        )
        .await
        .unwrap();

        let error = host
            .register_trusted_with_capabilities(
                Arc::new(PingPlugin::default()),
                "dev.bkm.ping/authority-duplicate",
                BTreeMap::new(),
                administration.clone(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            PluginHostError::DuplicateAuthorityProvider(TrustedAuthorityProvider::Administration)
        ));

        host.register_trusted(
            Arc::new(PingPlugin::default()),
            "dev.bkm.ping/authority-upgrade",
            BTreeMap::new(),
        )
        .await
        .unwrap();
        let error = host
            .upgrade_trusted_with_capabilities(
                "dev.bkm.ping/authority-upgrade",
                Arc::new(PingPlugin::default()),
                BTreeMap::new(),
                administration,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            PluginHostError::DuplicateAuthorityProvider(TrustedAuthorityProvider::Administration)
        ));
    }

    #[test]
    fn rejects_side_effects_with_ignore_disposition() {
        let error = validate_output(
            &plugin_without_grants(),
            &reply_output(Disposition::Ignore),
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("Ignore disposition"));
    }

    #[test]
    fn rejects_stop_without_permission() {
        let error = validate_output(
            &plugin_without_grants(),
            &HandlerOutput {
                disposition: Disposition::Stop,
                ..HandlerOutput::default()
            },
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("stop_propagation"));
    }

    #[tokio::test]
    async fn committed_parent_recovers_unknown_completion_without_reinvocation() {
        let store = PluginStore::in_memory().unwrap();
        let instance_id = "dev.bkm.recovery/default";
        let source_event = PluginEventEnvelope {
            protocol_version: "1.0.0".to_owned(),
            event_id: "event-1".to_owned(),
            delivery_id: "delivery-1".to_owned(),
            invocation_id: "invocation-1".to_owned(),
            occurred_at_ms: None,
            received_at_ms: 1,
            adapter_id: "mock".to_owned(),
            event_type: "message.created".to_owned(),
            trace_id: None,
            payload: json!({"text":"/ping"}),
            extensions: Vec::new(),
        };
        let origin = OutboxOrigin {
            source_event_id: source_event.event_id.clone(),
            adapter_id: "mock".to_owned(),
            platform: Some("mock".to_owned()),
            reply_target: Some(MessageTarget::Group {
                group_id: "group-1".to_owned(),
            }),
            source_message_id: Some("message-1".to_owned()),
            button_callback: false,
            webhook: false,
            qq_bot_mentioned: false,
            qq_command_mention: false,
        };
        store
            .begin_delivery(instance_id, &source_event, &origin, 1)
            .unwrap()
            .unwrap();
        store
            .commit(
                instance_id,
                &source_event.invocation_id,
                &[],
                &[PluginCommand {
                    command_id: "reply".to_owned(),
                    kind: "message.reply".to_owned(),
                    idempotency_key: None,
                    deadline_ms: None,
                    payload: json!({"content":"pong"}),
                }],
                CommitOptions::new(0)
                    .with_origin(&origin)
                    .with_delivery(&source_event.event_id, &source_event.delivery_id),
            )
            .unwrap();

        let events = Arc::new(StdMutex::new(Vec::new()));
        let plugin = Arc::new(CompletionRecoveryPlugin {
            manifest: PluginManifest::from_toml(
                r#"
                    manifest_version = 1
                    id = "dev.bkm.recovery"
                    version = "0.1.0"
                    protocol = ">=1.0,<2.0"

                    [metadata]
                    default_locale = "en"

                    [metadata.locales.en]
                    name = "Recovery"

                    [[subscriptions]]
                    id = "action-results"
                    event = "action.completed"
                "#,
            )
            .unwrap(),
            events: events.clone(),
        });
        let mut host = StaticPluginHost::new(store.clone());
        host.register_trusted(plugin, instance_id, BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(events.lock().unwrap().as_slice(), ["action.completed"]);
        assert!(store.pending_commands(instance_id).unwrap().is_empty());
        assert!(
            store
                .begin_delivery(
                    instance_id,
                    &PluginEventEnvelope {
                        delivery_id: "delivery-2".to_owned(),
                        invocation_id: "invocation-2".to_owned(),
                        ..source_event
                    },
                    &origin,
                    2,
                )
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn webhook_completion_recovery_checks_platform_and_current_subscription() {
        for (platform, subscribes, expected) in [
            ("onebot.11", true, 0),
            ("qq.official", false, 0),
            ("qq.official", true, 1),
        ] {
            let store = PluginStore::in_memory().unwrap();
            let instance = "dev.bkm.ping/webhook-recovery";
            let event = PluginEventEnvelope {
                protocol_version: BPP_VERSION.to_owned(),
                event_id: "action/invocation/send".to_owned(),
                delivery_id: "delivery".to_owned(),
                invocation_id: "invocation".to_owned(),
                occurred_at_ms: None,
                received_at_ms: 1,
                adapter_id: "mock".to_owned(),
                event_type: "action.completed".to_owned(),
                trace_id: None,
                payload: json!({}),
                extensions: Vec::new(),
            };
            let origin = OutboxOrigin {
                platform: Some(platform.to_owned()),
                webhook: true,
                ..origin_for_test(&event.event_id)
            };
            store
                .enqueue_delivery(instance, &event, &origin, 1)
                .unwrap();
            let mut manifest = PingPlugin::default().manifest().clone();
            if subscribes {
                manifest.commands[0].qq_group_panel = None;
                manifest.subscriptions[0].event = "action.completed".to_owned();
                manifest.subscriptions[0].scopes.clear();
            }
            let events = Arc::new(StdMutex::new(Vec::new()));
            let plugin = Arc::new(CompletionRecoveryPlugin {
                manifest,
                events: events.clone(),
            });
            let mut host =
                StaticPluginHost::new(store.clone()).with_adapter(Arc::new(RecoveryAdapter {
                    id: AdapterId::new("mock"),
                }));
            host.register_trusted(plugin, instance, BTreeMap::new())
                .await
                .unwrap();
            assert_eq!(events.lock().unwrap().len(), expected, "{platform}");
            assert!(
                store
                    .pending_deliveries(instance, i64::MAX)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn recovered_completion_depth_limit_is_persistent() {
        let store = PluginStore::in_memory().unwrap();
        let instance_id = "dev.bkm.recovery/default";
        let envelope = PluginEventEnvelope {
            protocol_version: "1.0.0".to_owned(),
            event_id: "action/invocation/command".to_owned(),
            delivery_id: "delivery-1".to_owned(),
            invocation_id: "invocation-1".to_owned(),
            occurred_at_ms: None,
            received_at_ms: 1,
            adapter_id: "mock".to_owned(),
            event_type: "action.completed".to_owned(),
            trace_id: None,
            payload: json!({}),
            extensions: vec![ExtensionPayload {
                namespace: ACTION_COMPLETION_DEPTH_NAMESPACE.to_owned(),
                schema_version: "1.0.0".to_owned(),
                content_type: "text/plain".to_owned(),
                data: b"65".to_vec(),
            }],
        };
        store
            .enqueue_delivery(
                instance_id,
                &envelope,
                &origin_for_test(&envelope.event_id),
                1,
            )
            .unwrap();

        let events = Arc::new(StdMutex::new(Vec::new()));
        let plugin = Arc::new(CompletionRecoveryPlugin {
            manifest: PluginManifest::from_toml(
                r#"
                    manifest_version = 1
                    id = "dev.bkm.recovery"
                    version = "0.1.0"
                    protocol = ">=1.0,<2.0"

                    [metadata]
                    default_locale = "en"

                    [metadata.locales.en]
                    name = "Recovery"

                    [[subscriptions]]
                    id = "action-results"
                    event = "action.completed"
                "#,
            )
            .unwrap(),
            events: events.clone(),
        });
        let mut host = StaticPluginHost::new(store.clone());
        host.register_trusted(plugin, instance_id, BTreeMap::new())
            .await
            .unwrap();

        assert!(events.lock().unwrap().is_empty());
        assert!(store.circuit_open(instance_id).unwrap());
        assert_eq!(store.dead_letters(Some(instance_id)).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn recovered_administration_requires_original_platform_binding() {
        for (platform, mention, should_grant) in [
            (Some("onebot11"), "", false),
            (None, "", false),
            (Some("qq.official"), "", true),
            // v0.1.8 persisted only the AT event type, never an OpenID check.
            (Some("qq.official"), "<@123> ", true),
            (
                Some("qq.official"),
                "<@0123456789ABCDEF0123456789ABCDEF> ",
                false,
            ),
        ] {
            let store = PluginStore::in_memory().unwrap();
            let instance_id = "dev.bkm.admin/recovery";
            let envelope = PluginEventEnvelope {
                protocol_version: "1.2.0".to_owned(),
                event_id: "recovered-grant".to_owned(),
                delivery_id: "delivery".to_owned(),
                invocation_id: "invocation".to_owned(),
                occurred_at_ms: None,
                received_at_ms: 0,
                adapter_id: "reused-adapter".to_owned(),
                event_type: "message.created".to_owned(),
                trace_id: None,
                payload: json!({"data": {
                    "text":format!("{mention}/admin grant delegated-id"),
                    "sender":{"id":"owner-id"}
                }}),
                extensions: Vec::new(),
            };
            let origin = OutboxOrigin {
                source_event_id: envelope.event_id.clone(),
                adapter_id: envelope.adapter_id.clone(),
                platform: platform.map(str::to_owned),
                reply_target: Some(MessageTarget::Group {
                    group_id: "group".to_owned(),
                }),
                source_message_id: Some("source-message".to_owned()),
                button_callback: false,
                webhook: false,
                qq_bot_mentioned: !mention.is_empty(),
                qq_command_mention: false,
            };
            store
                .enqueue_delivery(instance_id, &envelope, &origin, 0)
                .unwrap();
            let mut host =
                StaticPluginHost::new(store.clone()).with_adapter(Arc::new(RecoveryAdapter {
                    id: AdapterId::new("reused-adapter"),
                }));
            host.register_trusted_with_capabilities(
                Arc::new(AdminPlugin::default()),
                instance_id,
                BTreeMap::from([("owners".to_owned(), json!(["owner-id"]))]),
                TrustedPluginCapabilities::default()
                    .with_authority_provider(TrustedAuthorityProvider::Administration),
            )
            .await
            .unwrap();
            assert_eq!(
                store
                    .state_get(instance_id, &delegated_admin_state_key("delegated-id"))
                    .unwrap()
                    .is_some(),
                should_grant,
                "unexpected recovery result for {platform:?}, mention {mention:?}"
            );
        }
    }

    #[tokio::test]
    async fn host_resolves_owner_admin_user_and_missing_sender_in_one_place() {
        let store = PluginStore::in_memory().unwrap();
        let mut host = StaticPluginHost::new(store.clone());
        host.register_trusted_with_capabilities(
            Arc::new(AdminPlugin::default()),
            "dev.bkm.admin/default",
            BTreeMap::from([("owners".to_owned(), json!(["owner-id"]))]),
            TrustedPluginCapabilities::default()
                .with_authority_provider(TrustedAuthorityProvider::Administration),
        )
        .await
        .unwrap();
        store
            .commit(
                "dev.bkm.admin/default",
                "seed-admin",
                &[StateOp::Put {
                    key: delegated_admin_state_key("admin-id"),
                    value: b"admin-id".to_vec(),
                    expected_revision: None,
                }],
                &[],
                CommitOptions::new(1024 * 1024),
            )
            .unwrap();

        let envelope = |sender: Option<&str>| PluginEventEnvelope {
            protocol_version: "1.2.0".to_owned(),
            event_id: "authority-test".to_owned(),
            delivery_id: "delivery".to_owned(),
            invocation_id: "invocation".to_owned(),
            occurred_at_ms: None,
            received_at_ms: 0,
            adapter_id: "qq.official".to_owned(),
            event_type: "message.created".to_owned(),
            trace_id: None,
            payload: sender.map_or_else(
                || json!({"data": {}}),
                |sender| json!({"data": {"sender": {"id": sender}}}),
            ),
            extensions: Vec::new(),
        };

        assert_eq!(
            host.resolve_caller_authority(&envelope(Some("owner-id")), None)
                .unwrap()
                .role,
            CallerRole::Owner
        );
        assert_eq!(
            host.resolve_caller_authority(&envelope(Some("admin-id")), None)
                .unwrap()
                .role,
            CallerRole::Admin
        );
        assert_eq!(
            host.resolve_caller_authority(&envelope(Some("ordinary")), None)
                .unwrap()
                .role,
            CallerRole::User
        );
        assert_eq!(
            host.resolve_caller_authority(&envelope(None), None)
                .unwrap()
                .role,
            CallerRole::User
        );
    }

    #[tokio::test]
    async fn command_catalog_only_contains_ready_plugin_instances() {
        let mut host = StaticPluginHost::new(PluginStore::in_memory().unwrap());
        host.register_trusted(
            Arc::new(PingPlugin::default()),
            "dev.bkm.ping/catalog",
            BTreeMap::new(),
        )
        .await
        .unwrap();

        assert_eq!(
            host.command_declarations()
                .unwrap()
                .iter()
                .map(|command| command.name.as_str())
                .collect::<Vec<_>>(),
            vec!["ping"]
        );

        host.shutdown().await.unwrap();
        assert_eq!(
            host.command_declarations().unwrap(),
            [] as [plugin_api::CommandDeclaration; 0]
        );
    }

    #[tokio::test]
    async fn authority_ignores_unmarked_instances_even_at_reserved_instance_id() {
        let mut host = StaticPluginHost::new(PluginStore::in_memory().unwrap());
        host.register_trusted(
            Arc::new(AdminPlugin::default()),
            "dev.bkm.admin/default",
            BTreeMap::from([("owners".to_owned(), json!(["claimed-owner"]))]),
        )
        .await
        .unwrap();
        let envelope = PluginEventEnvelope {
            protocol_version: "1.2.0".to_owned(),
            event_id: "untrusted-authority".to_owned(),
            delivery_id: "delivery".to_owned(),
            invocation_id: "invocation".to_owned(),
            occurred_at_ms: None,
            received_at_ms: 0,
            adapter_id: "qq.official".to_owned(),
            event_type: "message.created".to_owned(),
            trace_id: None,
            payload: json!({"data": {"sender": {"id": "claimed-owner"}}}),
            extensions: Vec::new(),
        };

        assert_eq!(
            host.resolve_caller_authority(&envelope, None).unwrap().role,
            CallerRole::User
        );
    }

    #[tokio::test]
    #[cfg(feature = "coverage-probes")]
    async fn devtools_cannot_supply_caller_authority() {
        let mut host = StaticPluginHost::new(PluginStore::in_memory().unwrap());
        host.register_trusted_with_capabilities(
            Arc::new(builtin_plugins::DevToolsPlugin::default()),
            "dev.bkm.devtools/default",
            BTreeMap::new(),
            TrustedPluginCapabilities::default()
                .with_platform_query(TrustedPlatformQuery::QqGuildApiPermissionList),
        )
        .await
        .unwrap();
        let envelope = PluginEventEnvelope {
            protocol_version: "1.2.0".to_owned(),
            event_id: "authority-source".to_owned(),
            delivery_id: "delivery".to_owned(),
            invocation_id: "invocation".to_owned(),
            occurred_at_ms: None,
            received_at_ms: 0,
            adapter_id: "qq.official".to_owned(),
            event_type: "message.created".to_owned(),
            trace_id: None,
            payload: json!({"data": {"sender": {"id": "owner-id"}}}),
            extensions: Vec::new(),
        };
        assert_eq!(
            host.resolve_caller_authority(&envelope, None).unwrap().role,
            CallerRole::User
        );
        host.register_trusted_with_capabilities(
            Arc::new(AdminPlugin::default()),
            "dev.bkm.admin/default",
            BTreeMap::from([("owners".to_owned(), json!(["owner-id"]))]),
            TrustedPluginCapabilities::default()
                .with_authority_provider(TrustedAuthorityProvider::Administration),
        )
        .await
        .unwrap();
        assert_eq!(
            host.resolve_caller_authority(&envelope, None).unwrap().role,
            CallerRole::Owner
        );
    }

    fn origin_for_test(event_id: &str) -> OutboxOrigin {
        OutboxOrigin {
            source_event_id: event_id.to_owned(),
            adapter_id: "mock".to_owned(),
            platform: Some("mock".to_owned()),
            reply_target: None,
            source_message_id: None,
            button_callback: false,
            webhook: false,
            qq_bot_mentioned: false,
            qq_command_mention: false,
        }
    }
}
