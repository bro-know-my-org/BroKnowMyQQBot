//! BKM plugin host implementation.

#![forbid(unsafe_code)]

mod http;
mod package;
mod runtime;
mod storage;
#[cfg(feature = "wasm")]
mod wasm;

pub(crate) use assets::AssetDigest;
pub use assets::{AssetError, AssetStore, StoredAsset};
pub use browser::{
    BrowserArtifact, BrowserExecution, BrowserExecutionError, BrowserExecutor,
    UnavailableBrowserExecutor,
};
pub use http::{HttpExecutionError, HttpExecutor, SecureHttpExecutor};
pub use package::{MAX_PLUGIN_PACKAGE_BYTES, PluginPackageError, ValidatedPluginPackage};
pub use runtime::{
    PluginHostError, PluginInstanceSnapshot, PluginInstanceState, PluginInstanceStatus,
    PluginManagementLease, StaticPluginHost, TrustedAuthorityProvider, TrustedPlatformQuery,
    TrustedPluginCapabilities, WebhookDelivery, invoke_management, validate_plugin_config,
};
pub use storage::{
    CommitOptions, DeadLetter, FailedDelivery, FailedDeliveryPage, LogicalArchive,
    LogicalArchiveError, LogicalArchiveManifest, LogicalSnapshot, LogicalStateEntry,
    MAX_LOGICAL_ARCHIVE_BYTES, OutboxOrigin, PluginInstallation, PluginInstallationStatus,
    PluginStore, StoreError,
};
#[cfg(feature = "wasm")]
pub use wasm::{WasmPlugin, WasmPluginError};
mod assets;
mod browser;
