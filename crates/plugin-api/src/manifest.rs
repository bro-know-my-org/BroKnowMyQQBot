//! BPP manifest types and compatibility validation.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use semver::{Version, VersionReq};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;
use url::Host;

use crate::{BPP_VERSION, PluginId, WEBHOOK_RECEIVED};

const MAX_PLUGIN_TIMEOUT_MS: u64 = 30_000;
const MAX_PLUGIN_MEMORY_MB: u32 = 256;
const MAX_PLUGIN_FUEL: u64 = 1_000_000_000_000;
const MAX_STORAGE_QUOTA_BYTES: u64 = 64 * 1024 * 1024;
const MAX_HTTP_PERMISSIONS: usize = 32;
const MAX_HTTP_PATH_PREFIXES: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub manifest_version: u32,
    pub id: PluginId,
    pub metadata: PluginMetadata,
    pub version: String,
    pub protocol: String,
    #[serde(default = "default_state_version")]
    pub state_version: u32,
    #[serde(default = "default_entry")]
    pub entry: String,
    #[serde(default)]
    pub runtime: PluginRuntimeConfig,
    #[serde(default)]
    pub subscriptions: Vec<Subscription>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub webhooks: Vec<WebhookDeclaration>,
    #[serde(default)]
    pub commands: Vec<CommandDeclaration>,
    #[serde(default)]
    pub permissions: PluginPermissions,
}

impl PluginManifest {
    pub fn from_toml(source: &str) -> Result<Self, ManifestError> {
        let value: toml::Value = toml::from_str(source).map_err(ManifestError::Toml)?;
        let manifest: Self = if value
            .as_table()
            .is_some_and(|table| table.contains_key("metadata"))
        {
            value.try_into().map_err(ManifestError::Toml)?
        } else {
            LegacyPluginManifest::try_from(value)?.into()
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.manifest_version != 1 {
            return Err(ManifestError::UnsupportedManifestVersion(
                self.manifest_version,
            ));
        }
        Version::parse(&self.version).map_err(ManifestError::PluginVersion)?;
        self.metadata.validate()?;
        if self.entry != "component.wasm" {
            return Err(ManifestError::InvalidEntry(self.entry.clone()));
        }
        let requirement =
            VersionReq::parse(&self.protocol).map_err(ManifestError::ProtocolRequirement)?;
        let host = Version::parse(BPP_VERSION).expect("BPP_VERSION must be valid SemVer");
        if !requirement.matches(&host) {
            return Err(ManifestError::IncompatibleProtocol {
                required: self.protocol.clone(),
                host: BPP_VERSION.to_owned(),
            });
        }
        let uses_bpp_1_1 = !self.permissions.browser.is_empty()
            || self
                .permissions
                .http
                .iter()
                .any(|permission| permission.credential.is_some())
            || self
                .permissions
                .actions
                .iter()
                .any(|action| matches!(action.as_str(), "media.reply" | "media.send"));
        if uses_bpp_1_1 && requirement_matches_bpp_1_0(&requirement) {
            return Err(ManifestError::FeatureRequiresProtocol11);
        }
        if self.permissions.actions.contains("media.create")
            && (0..5).any(|minor| requirement_matches_bpp_minor(&requirement, minor))
        {
            return Err(ManifestError::FeatureRequiresProtocol15);
        }
        if self.uses_qq_rich_messages()
            && (0..7).any(|minor| requirement_matches_bpp_minor(&requirement, minor))
        {
            return Err(ManifestError::FeatureRequiresProtocol17);
        }
        if self.uses_http_transfers()
            && (0..9).any(|minor| requirement_matches_bpp_minor(&requirement, minor))
        {
            return Err(ManifestError::FeatureRequiresProtocol19);
        }
        self.validate_webhooks(&requirement)?;
        if self.runtime.max_concurrency == 0 {
            return Err(ManifestError::ZeroConcurrency);
        }
        if self.runtime.max_concurrency > 1024 {
            return Err(ManifestError::ExcessiveConcurrency(
                self.runtime.max_concurrency,
            ));
        }
        if self.runtime.timeout_ms == 0 || self.runtime.timeout_ms > MAX_PLUGIN_TIMEOUT_MS {
            return Err(ManifestError::InvalidTimeout(self.runtime.timeout_ms));
        }
        if self.runtime.memory_mb == 0 || self.runtime.memory_mb > MAX_PLUGIN_MEMORY_MB {
            return Err(ManifestError::InvalidMemoryLimit(self.runtime.memory_mb));
        }
        if self.runtime.fuel == 0 || self.runtime.fuel > MAX_PLUGIN_FUEL {
            return Err(ManifestError::InvalidFuelLimit(self.runtime.fuel));
        }
        if self.permissions.storage_quota_bytes > MAX_STORAGE_QUOTA_BYTES {
            return Err(ManifestError::InvalidStorageQuota(
                self.permissions.storage_quota_bytes,
            ));
        }
        self.validate_actions()?;
        let mut subscription_ids = BTreeSet::new();
        for subscription in &self.subscriptions {
            if subscription.id.is_empty() || subscription.event.is_empty() {
                return Err(ManifestError::InvalidSubscription);
            }
            if !subscription_ids.insert(&subscription.id) {
                return Err(ManifestError::DuplicateSubscription(
                    subscription.id.clone(),
                ));
            }
        }
        validate_commands(&self.commands)?;
        self.validate_qq_group_panels(&requirement)?;
        validate_http_permissions(&self.permissions.http)?;
        for permission in &self.permissions.browser {
            permission.validate()?;
        }
        Ok(())
    }

    fn validate_qq_group_panels(&self, requirement: &VersionReq) -> Result<(), ManifestError> {
        if !self.commands.iter().any(|cmd| cmd.qq_group_panel.is_some()) {
            return Ok(());
        }
        if (0..10).any(|minor| requirement_matches_bpp_minor(requirement, minor)) {
            return Err(ManifestError::FeatureRequiresProtocol110);
        }
        if !self.subscriptions.iter().any(|subscription| {
            subscription.event == "message.created"
                && (subscription.scopes.is_empty() || subscription.scopes.contains("group"))
        }) {
            return Err(ManifestError::MissingPanelSubscription);
        }
        for command in &self.commands {
            if let Some(panel) = &command.qq_group_panel {
                panel.validate(command)?;
            }
        }
        Ok(())
    }

    fn validate_actions(&self) -> Result<(), ManifestError> {
        for action in &self.permissions.actions {
            if !matches!(
                action.as_str(),
                "message.reply"
                    | "message.send"
                    | "media.reply"
                    | "media.send"
                    | "media.create"
                    | "http.download"
                    | "http.upload"
                    | crate::QQ_MARKDOWN_REPLY
                    | crate::QQ_MARKDOWN_SEND
                    | crate::QQ_BUTTON_ACK
            ) {
                return Err(ManifestError::UnsupportedAction(action.clone()));
            }
        }
        Ok(())
    }

    fn validate_webhooks(&self, requirement: &VersionReq) -> Result<(), ManifestError> {
        let mut subscriptions = self
            .subscriptions
            .iter()
            .filter(|subscription| subscription.event == WEBHOOK_RECEIVED)
            .peekable();
        if self.webhooks.is_empty() && subscriptions.peek().is_none() {
            return Ok(());
        }
        if (0..8).any(|minor| requirement_matches_bpp_minor(requirement, minor)) {
            return Err(ManifestError::FeatureRequiresProtocol18);
        }
        let mut ids = BTreeSet::new();
        if subscriptions.peek().is_none()
            || subscriptions.any(|subscription| !subscription.scopes.is_empty())
            || self.webhooks.is_empty()
            || self.webhooks.len() > 16
            || !self.webhooks.iter().all(|hook| {
                is_valid_webhook_name(&hook.id)
                    && ids.insert(&hook.id)
                    && hook.method == "POST"
                    && hook.content_type == "application/json"
            })
        {
            return Err(ManifestError::InvalidWebhooks);
        }
        Ok(())
    }

    pub fn uses_http_transfers(&self) -> bool {
        self.permissions.actions.contains("http.download")
            || self.permissions.actions.contains("http.upload")
    }

    pub fn uses_qq_rich_messages(&self) -> bool {
        self.permissions.actions.iter().any(|action| {
            matches!(
                action.as_str(),
                crate::QQ_MARKDOWN_REPLY | crate::QQ_MARKDOWN_SEND | crate::QQ_BUTTON_ACK
            )
        }) || self
            .subscriptions
            .iter()
            .any(|subscription| subscription.event == crate::QQ_BUTTON_CLICKED)
    }

    pub const fn timeout(&self) -> Duration {
        Duration::from_millis(self.runtime.timeout_ms)
    }

    pub fn requested_capabilities(&self) -> BTreeSet<String> {
        let mut capabilities = self.permissions.actions.clone();
        if !self.permissions.http.is_empty() {
            capabilities.insert("http.request".to_owned());
            capabilities.extend(self.permissions.http.iter().map(HttpPermission::capability));
            capabilities.extend(
                self.permissions
                    .http
                    .iter()
                    .filter_map(HttpPermission::credential_capability),
            );
        }
        if !self.permissions.browser.is_empty() {
            capabilities.insert("browser.run".to_owned());
            capabilities.extend(
                self.permissions
                    .browser
                    .iter()
                    .flat_map(BrowserPermission::capabilities),
            );
        }
        if self.permissions.storage == StoragePermission::Private {
            capabilities.insert("storage.private".to_owned());
        }
        if self.permissions.stop_propagation {
            capabilities.insert("event.stop_propagation".to_owned());
        }
        if self.permissions.scheduler {
            capabilities.insert("schedule.create".to_owned());
            capabilities.insert("schedule.cancel".to_owned());
        }
        capabilities.extend(
            self.permissions
                .event_extensions
                .iter()
                .map(|extension| format!("event.extension.{extension}")),
        );
        capabilities
    }
}

fn is_valid_command_token(value: &str) -> bool {
    !value.is_empty()
        && !value.chars().any(char::is_whitespace)
        && !value.chars().any(char::is_control)
}

fn validate_commands(commands: &[CommandDeclaration]) -> Result<(), ManifestError> {
    let mut command_names = BTreeSet::new();
    for command in commands {
        for name in std::iter::once(&command.name).chain(&command.aliases) {
            if !is_valid_command_token(name) {
                return Err(ManifestError::InvalidCommand(name.clone()));
            }
            if !command_names.insert(name) {
                return Err(ManifestError::DuplicateCommand(name.clone()));
            }
        }
        let mut subcommand_names = BTreeSet::new();
        for subcommand in &command.subcommands {
            if !is_valid_command_token(&subcommand.name) {
                return Err(ManifestError::InvalidSubcommand {
                    command: command.name.clone(),
                    subcommand: subcommand.name.clone(),
                });
            }
            if !subcommand_names.insert(&subcommand.name) {
                return Err(ManifestError::DuplicateSubcommand {
                    command: command.name.clone(),
                    subcommand: subcommand.name.clone(),
                });
            }
        }
    }
    Ok(())
}

fn requirement_matches_bpp_1_0(requirement: &VersionReq) -> bool {
    requirement_matches_bpp_minor(requirement, 0)
}

fn requirement_matches_bpp_minor(requirement: &VersionReq, minor: u64) -> bool {
    let mut candidate_patches = BTreeSet::from([0, u64::MAX]);
    for comparator in &requirement.comparators {
        if comparator.major == 1 && comparator.minor.is_none_or(|value| value == minor) {
            if let Some(patch) = comparator.patch {
                candidate_patches.insert(patch);
                candidate_patches.insert(patch.saturating_sub(1));
                candidate_patches.insert(patch.saturating_add(1));
            }
        }
    }
    candidate_patches
        .into_iter()
        .any(|patch| requirement.matches(&Version::new(1, minor, patch)))
}

fn validate_http_permissions(permissions: &[HttpPermission]) -> Result<(), ManifestError> {
    if permissions.len() > MAX_HTTP_PERMISSIONS {
        return Err(ManifestError::InvalidHttpPermission(format!(
            "a manifest may declare at most {MAX_HTTP_PERMISSIONS} HTTP permissions"
        )));
    }
    for permission in permissions {
        permission.validate()?;
    }
    for (index, permission) in permissions.iter().enumerate() {
        for other in &permissions[index + 1..] {
            if http_permissions_have_credential_conflict(permission, other) {
                return Err(ManifestError::InvalidHttpPermission(
                    "overlapping HTTP permissions must use the same named credential".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyPluginManifest {
    manifest_version: u32,
    id: PluginId,
    name: String,
    version: String,
    protocol: String,
    #[serde(default = "default_state_version")]
    state_version: u32,
    #[serde(default)]
    description: String,
    #[serde(default = "default_entry")]
    entry: String,
    #[serde(default)]
    runtime: PluginRuntimeConfig,
    #[serde(default)]
    subscriptions: Vec<Subscription>,
    #[serde(default)]
    webhooks: Vec<WebhookDeclaration>,
    #[serde(default)]
    commands: Vec<CommandDeclaration>,
    #[serde(default)]
    permissions: PluginPermissions,
}

impl TryFrom<toml::Value> for LegacyPluginManifest {
    type Error = ManifestError;

    fn try_from(value: toml::Value) -> Result<Self, Self::Error> {
        value.try_into().map_err(ManifestError::Toml)
    }
}

impl From<LegacyPluginManifest> for PluginManifest {
    fn from(legacy: LegacyPluginManifest) -> Self {
        Self {
            manifest_version: legacy.manifest_version,
            id: legacy.id,
            metadata: PluginMetadata::single_locale("en", legacy.name, legacy.description),
            version: legacy.version,
            protocol: legacy.protocol,
            state_version: legacy.state_version,
            entry: legacy.entry,
            runtime: legacy.runtime,
            subscriptions: legacy.subscriptions,
            webhooks: legacy.webhooks,
            commands: legacy.commands,
            permissions: legacy.permissions,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WebhookDeclaration {
    pub id: String,
    pub method: String,
    pub content_type: String,
}

pub fn is_valid_webhook_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginMetadata {
    pub default_locale: String,
    pub locales: BTreeMap<String, LocalizedPluginMetadata>,
}

impl PluginMetadata {
    pub fn single_locale(
        locale: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        let locale = locale.into();
        Self {
            default_locale: locale.clone(),
            locales: BTreeMap::from([(
                locale,
                LocalizedPluginMetadata {
                    name: name.into(),
                    description: description.into(),
                },
            )]),
        }
    }

    pub fn resolve(
        &self,
        requested_locale: &str,
    ) -> Result<&LocalizedPluginMetadata, ManifestError> {
        self.validate()?;
        let canonical_locale = requested_locale
            .parse::<language_tags::LanguageTag>()
            .map_or_else(|_| requested_locale.to_owned(), |tag| tag.to_string());
        if let Some(metadata) = self.locales.get(&canonical_locale) {
            return Ok(metadata);
        }
        let mut candidate = canonical_locale.as_str();
        while let Some((prefix, _)) = candidate.rsplit_once('-') {
            candidate = prefix;
            if let Some(metadata) = self.locales.get(candidate) {
                return Ok(metadata);
            }
        }
        self.locales.get(&self.default_locale).ok_or_else(|| {
            ManifestError::InvalidMetadata(
                "metadata.default_locale must exist in metadata.locales".to_owned(),
            )
        })
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if self.locales.is_empty() || self.locales.len() > 16 {
            return Err(ManifestError::InvalidMetadata(
                "metadata must contain between 1 and 16 locales".to_owned(),
            ));
        }
        if !self.locales.contains_key(&self.default_locale) {
            return Err(ManifestError::InvalidMetadata(
                "metadata.default_locale must exist in metadata.locales".to_owned(),
            ));
        }
        for (locale, metadata) in &self.locales {
            if !is_canonical_locale(locale) {
                return Err(ManifestError::InvalidMetadata(format!(
                    "locale `{locale}` is not a supported canonical BCP 47 tag"
                )));
            }
            let name_length = metadata.name.chars().count();
            if name_length == 0 || name_length > 128 {
                return Err(ManifestError::InvalidMetadata(format!(
                    "locale `{locale}` name must contain between 1 and 128 characters"
                )));
            }
            if metadata.description.len() > 4096 {
                return Err(ManifestError::InvalidMetadata(format!(
                    "locale `{locale}` description exceeds 4096 bytes"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LocalizedPluginMetadata {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

fn is_canonical_locale(locale: &str) -> bool {
    locale
        .parse::<language_tags::LanguageTag>()
        .is_ok_and(|tag| tag.to_string() == locale)
}

const fn default_state_version() -> u32 {
    1
}

fn default_entry() -> String {
    "component.wasm".to_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginRuntimeConfig {
    #[serde(default)]
    pub mode: RuntimeMode,
    #[serde(default = "default_max_concurrency")]
    pub max_concurrency: u32,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_memory_mb")]
    pub memory_mb: u32,
    #[serde(default = "default_fuel")]
    pub fuel: u64,
}

impl Default for PluginRuntimeConfig {
    fn default() -> Self {
        Self {
            mode: RuntimeMode::Serial,
            max_concurrency: default_max_concurrency(),
            timeout_ms: default_timeout_ms(),
            memory_mb: default_memory_mb(),
            fuel: default_fuel(),
        }
    }
}

const fn default_max_concurrency() -> u32 {
    1
}

const fn default_timeout_ms() -> u64 {
    3_000
}

const fn default_memory_mb() -> u32 {
    64
}

const fn default_fuel() -> u64 {
    10_000_000
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeMode {
    #[default]
    Serial,
    Partitioned,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    pub id: String,
    pub event: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub scopes: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CommandDeclaration {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub description: String,
    /// Controls discovery in help and QQ panels without granting execution rights.
    #[serde(default, skip_serializing_if = "Audience::is_public")]
    pub audience: Audience,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subcommands: Vec<SubcommandDeclaration>,
    #[serde(
        default,
        deserialize_with = "panel_table",
        skip_serializing_if = "Option::is_none"
    )]
    pub qq_group_panel: Option<QqGroupPanel>,
}

// A derived struct deserializer also accepts positional arrays. An empty array
// must never opt a command into publication by defaulting both panel fields.
fn panel_table<'de, D: Deserializer<'de>>(input: D) -> Result<Option<QqGroupPanel>, D::Error> {
    Option::<toml::Table>::deserialize(input)?
        .map(|table| {
            toml::Value::Table(table)
                .try_into()
                .map_err(serde::de::Error::custom)
        })
        .transpose()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QqGroupPanel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// QQ group administrator visibility is independent of Bot authorization.
    #[serde(default)]
    pub only_admin: bool,
}

impl QqGroupPanel {
    fn validate(&self, command: &CommandDeclaration) -> Result<(), ManifestError> {
        let invalid = |reason| ManifestError::InvalidGroupPanel {
            command: command.name.clone(),
            reason,
        };
        match command.audience {
            Audience::Public => {}
            Audience::Admin if self.only_admin => {}
            Audience::Admin => return Err(invalid("admin commands require only_admin = true")),
            _ => return Err(invalid("only public and admin commands may be listed")),
        }
        if command.name.starts_with('/')
            || command.name.contains(['*', '?'])
            || panel_weight(&command.name) > 14
        {
            return Err(invalid(
                "name must omit wildcards and the leading slash and have weight at most 14",
            ));
        }
        let description = self.description.as_deref().unwrap_or(&command.description);
        if description.trim().is_empty()
            || description.chars().any(char::is_control)
            || panel_weight(description) > 30
        {
            return Err(invalid(
                "description must be nonblank, free of controls and have weight at most 30",
            ));
        }
        Ok(())
    }
}

fn panel_weight(text: &str) -> usize {
    text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubcommandDeclaration {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Omission intentionally means `public`, independently of the parent.
    #[serde(default, skip_serializing_if = "Audience::is_public")]
    pub audience: Audience,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Audience {
    #[default]
    Public,
    Admin,
    Owner,
    DevDiagnostic,
    Hidden,
}

impl Audience {
    pub const fn is_public(value: &Self) -> bool {
        matches!(value, Self::Public)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginPermissions {
    #[serde(default)]
    pub actions: BTreeSet<String>,
    #[serde(default)]
    pub event_extensions: BTreeSet<String>,
    #[serde(default)]
    pub http: Vec<HttpPermission>,
    #[serde(default)]
    pub browser: Vec<BrowserPermission>,
    #[serde(default)]
    pub storage: StoragePermission,
    #[serde(default)]
    pub storage_quota_bytes: u64,
    #[serde(default)]
    pub scheduler: bool,
    #[serde(default)]
    pub stop_propagation: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BrowserPermission {
    #[serde(default = "default_https_scheme")]
    pub scheme: String,
    pub host: String,
    #[serde(default = "default_https_port")]
    pub port: u16,
    #[serde(default = "default_http_path_prefixes")]
    pub path_prefixes: BTreeSet<String>,
    pub capabilities: BTreeSet<String>,
}

impl<'de> Deserialize<'de> for BrowserPermission {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WirePermission {
            #[serde(default = "default_https_scheme")]
            scheme: String,
            host: String,
            #[serde(default)]
            port: Option<u16>,
            #[serde(default = "default_http_path_prefixes")]
            path_prefixes: BTreeSet<String>,
            capabilities: BTreeSet<String>,
        }

        let wire = WirePermission::deserialize(deserializer)?;
        let port = wire
            .port
            .unwrap_or(if wire.scheme == "http" { 80 } else { 443 });
        Ok(Self {
            scheme: wire.scheme,
            host: wire.host,
            port,
            path_prefixes: wire.path_prefixes,
            capabilities: wire.capabilities,
        })
    }
}

impl BrowserPermission {
    pub fn capabilities(&self) -> impl Iterator<Item = String> + '_ {
        self.capabilities.iter().map(|capability| {
            format!(
                "browser.origin.{}.{}:{}.{}",
                self.scheme, self.host, self.port, capability
            )
        })
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if !matches!(self.scheme.as_str(), "http" | "https") {
            return Err(ManifestError::InvalidBrowserPermission(
                "scheme must be `http` or `https`".to_owned(),
            ));
        }
        validate_public_host_and_paths(&self.host, self.port, &self.path_prefixes)
            .map_err(ManifestError::InvalidBrowserPermission)?;
        if self.capabilities.is_empty()
            || self.capabilities.iter().any(|capability| {
                !matches!(
                    capability.as_str(),
                    "navigate" | "interact" | "extract_text" | "screenshot"
                )
            })
        {
            return Err(ManifestError::InvalidBrowserPermission(
                "capabilities must contain supported browser operations".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HttpPermission {
    pub host: String,
    #[serde(default = "default_https_port")]
    pub port: u16,
    #[serde(default = "default_http_methods")]
    pub methods: BTreeSet<String>,
    #[serde(default = "default_http_path_prefixes")]
    pub path_prefixes: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

impl HttpPermission {
    pub fn capability(&self) -> String {
        format!("http.host.{}:{}", self.host, self.port)
    }

    pub fn credential_capability(&self) -> Option<String> {
        self.credential
            .as_ref()
            .map(|name| format!("http.credential.{name}"))
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if self.path_prefixes.len() > MAX_HTTP_PATH_PREFIXES {
            return Err(ManifestError::InvalidHttpPermission(format!(
                "an HTTP permission may declare at most {MAX_HTTP_PATH_PREFIXES} path prefixes"
            )));
        }
        validate_public_host_and_paths(&self.host, self.port, &self.path_prefixes)
            .map_err(ManifestError::InvalidHttpPermission)?;
        if self.methods.is_empty()
            || self.methods.iter().any(|method| {
                !matches!(
                    method.as_str(),
                    "DELETE" | "GET" | "HEAD" | "PATCH" | "POST" | "PUT"
                )
            })
        {
            return Err(ManifestError::InvalidHttpPermission(
                "methods must use supported uppercase HTTP methods".to_owned(),
            ));
        }
        if self
            .credential
            .as_ref()
            .is_some_and(|name| !is_valid_http_credential_name(name))
        {
            return Err(ManifestError::InvalidHttpPermission(
                "credential must match [a-z0-9][a-z0-9_]{0,63} and must not end with `_`"
                    .to_owned(),
            ));
        }
        Ok(())
    }
}

#[must_use]
pub fn is_valid_http_credential_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('_')
        && !name.ends_with('_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn http_permissions_have_credential_conflict(
    permission: &HttpPermission,
    other: &HttpPermission,
) -> bool {
    permission.host == other.host
        && permission.port == other.port
        && permission.credential != other.credential
        && permission
            .methods
            .iter()
            .any(|method| other.methods.contains(method))
        && permission.path_prefixes.iter().any(|prefix| {
            other.path_prefixes.iter().any(|other_prefix| {
                url_path_matches_prefix(prefix, other_prefix)
                    || url_path_matches_prefix(other_prefix, prefix)
            })
        })
}

fn validate_public_host_and_paths(
    host: &str,
    port: u16,
    path_prefixes: &BTreeSet<String>,
) -> Result<(), String> {
    let Ok(Host::Domain(normalized)) = Host::parse(host) else {
        return Err("host must be a DNS name, not an IP literal".to_owned());
    };
    if normalized != host
        || has_dns_suffix(&normalized, "localhost")
        || has_dns_suffix(&normalized, "local")
        || has_dns_suffix(&normalized, "internal")
        || has_dns_suffix(&normalized, "home.arpa")
    {
        return Err("host must be a normalized public DNS name".to_owned());
    }
    if port == 0 {
        return Err("port must be non-zero".to_owned());
    }
    if path_prefixes.is_empty()
        || path_prefixes.iter().any(|path| {
            !path.starts_with('/')
                || path.len() > 2048
                || path.contains(['?', '#', '%'])
                || path.contains('\\')
                || path.split('/').any(|segment| matches!(segment, "." | ".."))
        })
    {
        return Err("path prefixes must be canonical absolute URL paths".to_owned());
    }
    Ok(())
}

#[must_use]
pub fn url_path_matches_prefix(path: &str, prefix: &str) -> bool {
    if path.contains(['?', '#', '%', '\\'])
        || path.split('/').any(|segment| matches!(segment, "." | ".."))
    {
        return false;
    }
    prefix == "/"
        || path == prefix
        || (path.starts_with(prefix)
            && (prefix.ends_with('/') || path.as_bytes().get(prefix.len()) == Some(&b'/')))
}

fn has_dns_suffix(host: &str, suffix: &str) -> bool {
    host == suffix
        || host
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

const fn default_https_port() -> u16 {
    443
}

fn default_https_scheme() -> String {
    "https".to_owned()
}

fn default_http_methods() -> BTreeSet<String> {
    BTreeSet::from(["GET".to_owned()])
}

fn default_http_path_prefixes() -> BTreeSet<String> {
    BTreeSet::from(["/".to_owned()])
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum StoragePermission {
    #[default]
    None,
    Private,
}

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("qq_group_panel requires a protocol range excluding versions before BPP 1.10")]
    FeatureRequiresProtocol110,
    #[error("qq_group_panel requires a message.created subscription covering group")]
    MissingPanelSubscription,
    #[error("invalid qq_group_panel for command `{command}`: {reason}")]
    InvalidGroupPanel {
        command: String,
        reason: &'static str,
    },
    #[error("HTTP asset transfers require a protocol range excluding versions before BPP 1.9")]
    FeatureRequiresProtocol19,
    #[error("webhook declarations require a protocol range that excludes versions before BPP 1.8")]
    FeatureRequiresProtocol18,
    #[error(
        "webhooks require 1–16 unique lower-case IDs, POST application/json, and an unscoped webhook.received subscription"
    )]
    InvalidWebhooks,
    #[error(
        "QQ Markdown and button capabilities require a protocol range that excludes BPP versions before 1.7"
    )]
    FeatureRequiresProtocol17,
    #[error("media.create requires a protocol range that excludes BPP versions before 1.5")]
    FeatureRequiresProtocol15,
    #[error("plugin manifest TOML is invalid")]
    Toml(#[source] toml::de::Error),
    #[error("unsupported plugin manifest version {0}")]
    UnsupportedManifestVersion(u32),
    #[error("plugin version is invalid")]
    PluginVersion(#[source] semver::Error),
    #[error("plugin protocol requirement is invalid")]
    ProtocolRequirement(#[source] semver::Error),
    #[error("plugin requires BPP `{required}`, host provides `{host}`")]
    IncompatibleProtocol { required: String, host: String },
    #[error(
        "browser, media, and named HTTP credential capabilities require a protocol range that excludes BPP 1.0"
    )]
    FeatureRequiresProtocol11,
    #[error("plugin max_concurrency must be greater than zero")]
    ZeroConcurrency,
    #[error("plugin max_concurrency {0} exceeds Host limit 1024")]
    ExcessiveConcurrency(u32),
    #[error("plugin timeout_ms {0} must be between 1 and 30000")]
    InvalidTimeout(u64),
    #[error("plugin memory_mb {0} must be between 1 and 256")]
    InvalidMemoryLimit(u32),
    #[error("plugin fuel {0} must be between 1 and 1000000000000")]
    InvalidFuelLimit(u64),
    #[error("plugin storage quota {0} exceeds Host limit 67108864")]
    InvalidStorageQuota(u64),
    #[error("plugin entry `{0}` is unsupported; BPP 1.x requires `component.wasm`")]
    InvalidEntry(String),
    #[error("plugin subscription must have non-empty id and event")]
    InvalidSubscription,
    #[error("duplicate plugin subscription `{0}`")]
    DuplicateSubscription(String),
    #[error("duplicate plugin command or alias `{0}`")]
    DuplicateCommand(String),
    #[error("invalid plugin command or alias {0:?}")]
    InvalidCommand(String),
    #[error("duplicate plugin subcommand `{command} {subcommand}`")]
    DuplicateSubcommand { command: String, subcommand: String },
    #[error("invalid plugin subcommand {command:?} {subcommand:?}")]
    InvalidSubcommand { command: String, subcommand: String },
    #[error("invalid plugin HTTP permission: {0}")]
    InvalidHttpPermission(String),
    #[error("invalid plugin browser permission: {0}")]
    InvalidBrowserPermission(String),
    #[error("unsupported BPP action capability `{0}`")]
    UnsupportedAction(String),
    #[error("invalid plugin display metadata: {0}")]
    InvalidMetadata(String),
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{
        Audience, BrowserPermission, HttpPermission, LocalizedPluginMetadata, ManifestError,
        PluginManifest, PluginMetadata, is_canonical_locale, is_valid_http_credential_name,
        url_path_matches_prefix,
    };

    #[test]
    fn accepts_canonical_bcp47_variants_and_extensions() {
        assert!(is_canonical_locale("sl-rozaj"));
        assert!(is_canonical_locale("en-US-u-ca-gregory"));
        assert!(!is_canonical_locale("en-us"));
    }

    #[test]
    fn parses_and_validates_manifest() {
        let manifest = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.ping"
                version = "0.1.0"
                protocol = ">=1.0,<2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "Ping"

                [[subscriptions]]
                id = "messages"
                event = "message.created"

                [permissions]
                actions = ["message.reply"]
                storage = "private"
                storage_quota_bytes = 1024
            "#,
        )
        .unwrap();

        assert_eq!(manifest.id.as_str(), "dev.bkm.ping");
        assert_eq!(manifest.subscriptions.len(), 1);
    }

    #[test]
    fn transfers_require_protocol_19() {
        for action in ["http.download", "http.upload"] {
            let mut manifest = PluginManifest::from_toml(include_str!(
                "../../../test-support/wasm-plugins/ping/plugin.toml"
            ))
            .unwrap();
            manifest.permissions.actions.insert(action.into());
            manifest.protocol = ">=1.8.99,<2".into();
            assert!(matches!(
                manifest.validate(),
                Err(ManifestError::FeatureRequiresProtocol19)
            ));
            manifest.protocol = ">=1.9,<2".into();
            manifest.validate().unwrap();
            assert!(manifest.requested_capabilities().contains(action));
        }
    }

    #[test]
    fn media_create_requires_protocol_15_but_old_manifests_remain_valid() {
        let source = include_str!("../../../test-support/wasm-plugins/ping/plugin.toml");
        let mut manifest = PluginManifest::from_toml(source).unwrap();
        for minor in 0..=4 {
            manifest.protocol = format!(">=1.{minor},<2.0");
            manifest.validate().unwrap();
            manifest
                .permissions
                .actions
                .insert("media.create".to_owned());
            assert!(matches!(
                manifest.validate(),
                Err(ManifestError::FeatureRequiresProtocol15)
            ));
            manifest.permissions.actions.remove("media.create");
        }
        manifest
            .permissions
            .actions
            .insert("media.create".to_owned());
        manifest.protocol = ">=1.4.99,<2.0".to_owned();
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::FeatureRequiresProtocol15)
        ));
        manifest.protocol = ">=1.5,<2.0".to_owned();
        manifest.validate().unwrap();
        assert!(manifest.requested_capabilities().contains("media.create"));
    }

    #[test]
    fn command_audience_defaults_to_public_and_parses_subcommands() {
        let manifest = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.admin"
                version = "0.1.0"
                protocol = ">=1.0,<2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "Admin"

                [[commands]]
                name = "admin"

                [[commands.subcommands]]
                name = "whoami"

                [[commands.subcommands]]
                name = "grant"
                audience = "owner"
            "#,
        )
        .unwrap();

        assert_eq!(manifest.commands[0].audience, Audience::Public);
        assert_eq!(
            manifest.commands[0].subcommands[0].audience,
            Audience::Public
        );
        assert_eq!(
            manifest.commands[0].subcommands[1].audience,
            Audience::Owner
        );
    }

    #[test]
    fn rejects_unknown_command_audience() {
        let error = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.invalid-audience"
                version = "0.1.0"
                protocol = ">=1.0,<2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "Invalid Audience"

                [[commands]]
                name = "secret"
                audience = "superuser"
            "#,
        )
        .unwrap_err();

        assert!(matches!(error, ManifestError::Toml(_)));
    }

    #[test]
    fn rejects_command_tokens_with_whitespace_or_control_characters() {
        for (field, name) in [
            ("command", "bad command"),
            ("command", "bad\ncommand"),
            ("subcommand", "bad subcommand"),
            ("subcommand", "bad\nsubcommand"),
        ] {
            let command_name = if field == "command" { name } else { "valid" };
            let manifest = format!(
                r#"
                    manifest_version = 1
                    id = "dev.bkm.invalid-token"
                    version = "0.1.0"
                    protocol = ">=1.0,<2.0"

                    [metadata]
                    default_locale = "en"

                    [metadata.locales.en]
                    name = "Invalid Token"

                    [[commands]]
                    name = {command_name:?}

                    {}
                "#,
                if field == "subcommand" {
                    format!("[[commands.subcommands]]\nname = {name:?}")
                } else {
                    String::new()
                }
            );
            let error = PluginManifest::from_toml(&manifest).unwrap_err();
            assert!(
                matches!(
                    (field, error),
                    ("command", ManifestError::InvalidCommand(_))
                        | ("subcommand", ManifestError::InvalidSubcommand { .. })
                ),
                "unexpected result for {name:?}"
            );
        }
    }

    #[test]
    fn migrates_legacy_v1_display_metadata() {
        let manifest = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.legacy"
                name = "Legacy"
                description = "Legacy metadata"
                version = "0.1.0"
                protocol = ">=1.0,<2.0"
            "#,
        )
        .unwrap();

        assert_eq!(manifest.metadata.default_locale, "en");
        assert_eq!(manifest.metadata.resolve("en").unwrap().name, "Legacy");
        assert_eq!(
            manifest.metadata.resolve("en").unwrap().description,
            "Legacy metadata"
        );
    }

    #[test]
    fn rejects_nonstandard_component_entry() {
        let error = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.entry"
                version = "0.1.0"
                protocol = ">=1.0,<2.0"
                entry = "guest.wasm"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "Entry"
            "#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("component.wasm"));
    }

    #[test]
    fn rejects_incompatible_protocol() {
        let error = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.future"
                version = "1.0.0"
                protocol = ">=2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "Future"
            "#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("host provides"));
    }

    #[test]
    fn rejects_unsupported_actions() {
        let error = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.recall"
                version = "1.0.0"
                protocol = ">=1.0,<2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "Recall"

                [permissions]
                actions = ["message.recall"]
            "#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("unsupported BPP action"));
    }

    #[test]
    fn validates_structured_http_permissions() {
        let manifest = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.http"
                version = "1.0.0"
                protocol = ">=1.0,<2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "HTTP"

                [[permissions.http]]
                host = "api.example.com"
                methods = ["GET"]
                path_prefixes = ["/v1/"]
            "#,
        )
        .unwrap();
        assert_eq!(manifest.permissions.http[0].port, 443);

        let error = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.http"
                version = "1.0.0"
                protocol = ">=1.0,<2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "HTTP"

                [[permissions.http]]
                host = "127.0.0.1"
            "#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("DNS name"));
    }

    #[test]
    fn validates_browser_permissions_and_capabilities() {
        let manifest = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.browser"
                version = "1.0.0"
                protocol = ">=1.1,<2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "Browser"

                [permissions]
                actions = ["media.reply"]

                [[permissions.browser]]
                scheme = "https"
                host = "example.com"
                port = 443
                path_prefixes = ["/"]
                capabilities = ["navigate", "screenshot"]
            "#,
        )
        .unwrap();
        let capabilities = manifest.requested_capabilities();
        assert!(capabilities.contains("browser.run"));
        assert!(capabilities.contains("browser.origin.https.example.com:443.navigate"));
        assert!(capabilities.contains("browser.origin.https.example.com:443.screenshot"));
        assert!(capabilities.contains("media.reply"));

        let http_permission: BrowserPermission = toml::from_str(
            r#"
                scheme = "http"
                host = "example.com"
                path_prefixes = ["/"]
                capabilities = ["navigate"]
            "#,
        )
        .unwrap();
        assert_eq!(http_permission.port, 80);
    }

    #[test]
    fn browser_permissions_require_bpp_1_1_and_strict_paths() {
        let error = PluginManifest::from_toml(
            r#"
                manifest_version = 1
                id = "dev.bkm.browser-old"
                version = "1.0.0"
                protocol = ">=1.0,<2.0"

                [metadata]
                default_locale = "en"

                [metadata.locales.en]
                name = "Browser Old"

                [[permissions.browser]]
                host = "example.com"
                capabilities = ["navigate"]
            "#,
        )
        .unwrap_err();
        assert!(matches!(error, ManifestError::FeatureRequiresProtocol11));

        let valid = BrowserPermission {
            scheme: "https".to_owned(),
            host: "example.com".to_owned(),
            port: 443,
            path_prefixes: BTreeSet::from(["/allowed".to_owned()]),
            capabilities: BTreeSet::from(["navigate".to_owned()]),
        };
        valid.validate().unwrap();
        assert!(url_path_matches_prefix("/allowed", "/allowed"));
        assert!(url_path_matches_prefix("/allowed/page", "/allowed"));
        assert!(!url_path_matches_prefix("/allowed-private", "/allowed"));
        assert!(!url_path_matches_prefix(
            "/allowed/%2e%2e/private",
            "/allowed"
        ));

        for permission in [
            BrowserPermission {
                scheme: "ftp".to_owned(),
                ..valid.clone()
            },
            BrowserPermission {
                host: "127.0.0.1".to_owned(),
                ..valid.clone()
            },
            BrowserPermission {
                host: "service.local".to_owned(),
                ..valid.clone()
            },
            BrowserPermission {
                port: 0,
                ..valid.clone()
            },
            BrowserPermission {
                path_prefixes: BTreeSet::new(),
                ..valid.clone()
            },
            BrowserPermission {
                path_prefixes: BTreeSet::from(["relative".to_owned()]),
                ..valid.clone()
            },
            BrowserPermission {
                path_prefixes: BTreeSet::from(["/bad%2fpath".to_owned()]),
                ..valid.clone()
            },
            BrowserPermission {
                capabilities: BTreeSet::new(),
                ..valid.clone()
            },
            BrowserPermission {
                capabilities: BTreeSet::from(["evaluate".to_owned()]),
                ..valid.clone()
            },
        ] {
            assert!(matches!(
                permission.validate(),
                Err(ManifestError::InvalidBrowserPermission(_))
            ));
        }
    }

    #[test]
    fn resolves_exact_base_and_default_locales() {
        let metadata = PluginMetadata {
            default_locale: "zh-CN".to_owned(),
            locales: BTreeMap::from([
                (
                    "en".to_owned(),
                    LocalizedPluginMetadata {
                        name: "Weather".to_owned(),
                        description: String::new(),
                    },
                ),
                (
                    "en-GB".to_owned(),
                    LocalizedPluginMetadata {
                        name: "British Weather".to_owned(),
                        description: String::new(),
                    },
                ),
                (
                    "zh-CN".to_owned(),
                    LocalizedPluginMetadata {
                        name: "天气".to_owned(),
                        description: String::new(),
                    },
                ),
            ]),
        };
        metadata.validate().unwrap();
        assert_eq!(metadata.resolve("en-GB").unwrap().name, "British Weather");
        assert_eq!(metadata.resolve("en-gb").unwrap().name, "British Weather");
        assert_eq!(metadata.resolve("en-US").unwrap().name, "Weather");
        assert_eq!(metadata.resolve("ja").unwrap().name, "天气");
    }

    #[test]
    fn resolves_nearest_script_locale_and_rejects_invalid_metadata() {
        let metadata = PluginMetadata {
            default_locale: "en".to_owned(),
            locales: BTreeMap::from([
                (
                    "en".to_owned(),
                    LocalizedPluginMetadata {
                        name: "English".to_owned(),
                        description: String::new(),
                    },
                ),
                (
                    "zh-Hans".to_owned(),
                    LocalizedPluginMetadata {
                        name: "简体中文".to_owned(),
                        description: String::new(),
                    },
                ),
            ]),
        };
        assert_eq!(metadata.resolve("zh-Hans-CN").unwrap().name, "简体中文");

        let invalid = PluginMetadata {
            default_locale: "en".to_owned(),
            locales: BTreeMap::new(),
        };
        assert!(invalid.resolve("en").is_err());
    }

    #[test]
    fn rejects_missing_default_and_noncanonical_locale() {
        let missing_default = PluginMetadata {
            default_locale: "zh-CN".to_owned(),
            locales: BTreeMap::from([(
                "en".to_owned(),
                LocalizedPluginMetadata {
                    name: "Example".to_owned(),
                    description: String::new(),
                },
            )]),
        };
        assert!(
            missing_default
                .validate()
                .unwrap_err()
                .to_string()
                .contains("default_locale")
        );

        let noncanonical = PluginMetadata::single_locale("zh-cn", "示例", "");
        assert!(
            noncanonical
                .validate()
                .unwrap_err()
                .to_string()
                .contains("canonical BCP 47")
        );
    }

    #[test]
    fn enforces_display_metadata_size_limits() {
        let empty_name = PluginMetadata::single_locale("en", "", "description");
        assert!(empty_name.validate().is_err());

        let long_name = PluginMetadata::single_locale("en", "x".repeat(129), "");
        assert!(long_name.validate().is_err());

        let long_description = PluginMetadata::single_locale("en", "Example", "x".repeat(4097));
        assert!(long_description.validate().is_err());
    }

    #[test]
    fn named_http_credentials_are_requested_as_separate_capabilities() {
        let manifest = PluginManifest::from_toml(
            r#"
manifest_version = 1
id = "io.github.example.issues"
version = "0.1.0"
protocol = ">=1.1,<2.0"
entry = "component.wasm"

[metadata]
default_locale = "en"
[metadata.locales.en]
name = "Issues"
description = "Creates issues"

[[permissions.http]]
host = "api.github.com"
methods = ["POST"]
path_prefixes = ["/repos/"]
credential = "github_issue"
"#,
        )
        .unwrap();
        let capabilities = manifest.requested_capabilities();
        assert!(capabilities.contains("http.request"));
        assert!(capabilities.contains("http.host.api.github.com:443"));
        assert!(capabilities.contains("http.credential.github_issue"));
    }

    #[test]
    fn named_http_credentials_enforce_identifier_boundaries_and_optional_omission() {
        assert!(is_valid_http_credential_name("a"));
        assert!(is_valid_http_credential_name(&"a".repeat(64)));
        for invalid in [
            String::new(),
            "_leading".to_owned(),
            "trailing_".to_owned(),
            "UPPERCASE".to_owned(),
            "with-dash".to_owned(),
            "a".repeat(65),
        ] {
            assert!(!is_valid_http_credential_name(&invalid));
        }

        let omitted: HttpPermission = toml::from_str(
            r#"
host = "api.github.com"
methods = ["GET"]
path_prefixes = ["/"]
"#,
        )
        .unwrap();
        assert_eq!(omitted.credential, None);
        omitted.validate().unwrap();
    }

    #[test]
    fn named_http_credentials_require_bpp_1_1() {
        let source = r#"
manifest_version = 1
id = "io.github.example.old-credential"
version = "0.1.0"
protocol = "PROTOCOL_REQUIREMENT"
entry = "component.wasm"

[metadata]
default_locale = "en"
[metadata.locales.en]
name = "Old Credential"

[[permissions.http]]
host = "api.github.com"
methods = ["POST"]
path_prefixes = ["/repos/"]
credential = "github_issue"
"#;
        for requirement in [
            ">=1.0,<2.0".to_owned(),
            format!(">=1.0.1,<= {}", crate::BPP_VERSION),
        ] {
            let error =
                PluginManifest::from_toml(&source.replace("PROTOCOL_REQUIREMENT", &requirement))
                    .unwrap_err();
            assert!(matches!(error, ManifestError::FeatureRequiresProtocol11));
        }
    }

    #[test]
    fn http_permission_and_path_prefix_counts_are_bounded() {
        let mut manifest = PluginManifest::from_toml(
            r#"
manifest_version = 1
id = "io.github.example.bounded"
version = "0.1.0"
protocol = ">=1.0,<2.0"
entry = "component.wasm"

[metadata]
default_locale = "en"
[metadata.locales.en]
name = "Bounded"
"#,
        )
        .unwrap();
        let permission = HttpPermission {
            host: "api.github.com".to_owned(),
            port: 443,
            methods: BTreeSet::from(["GET".to_owned()]),
            path_prefixes: BTreeSet::from(["/".to_owned()]),
            credential: None,
        };
        manifest.permissions.http = vec![permission.clone(); 33];
        assert!(manifest.validate().is_err());

        let mut too_many_paths = permission;
        too_many_paths.path_prefixes = (0..33).map(|index| format!("/path-{index}")).collect();
        assert!(too_many_paths.validate().is_err());
    }

    #[test]
    fn rejects_overlapping_http_permissions_with_different_credentials() {
        let error = PluginManifest::from_toml(
            r#"
manifest_version = 1
id = "io.github.example.ambiguous"
version = "0.1.0"
protocol = ">=1.1,<2.0"
entry = "component.wasm"

[metadata]
default_locale = "en"
[metadata.locales.en]
name = "Ambiguous"

[[permissions.http]]
host = "api.github.com"
methods = ["POST"]
path_prefixes = ["/repos/"]
credential = "github_issue"

[[permissions.http]]
host = "api.github.com"
methods = ["POST"]
path_prefixes = ["/repos/example/"]
credential = "other_token"
"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("overlapping HTTP permissions"));
    }
}
