//! QQ panel publication is independent of command dispatch and authorization.
mod journal;
mod plan;
mod sync;
#[cfg(test)]
mod tests;

use qqbot_protocol::panel::{PanelItem, PanelItemType};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use tracing::warn;

type Groups = BTreeSet<String>;
type Desired = BTreeMap<String, Vec<PanelItem>>;
type Catalog = Vec<(String, String, plugin_api::CommandDeclaration)>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    adapter_id: String,
    group_openids: Vec<String>,
    commands: Vec<Selection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    plugin_id: String,
    instance_id: String,
    name: String,
}

pub(crate) fn validate(qq: &crate::config::QqConfig) -> Result<(), &'static str> {
    let mut groups = BTreeSet::new();
    let adapter = if qq.transport == "webhook" {
        "qq-official-webhook"
    } else {
        "qq-official-main"
    };
    let invalid = |s: &str| {
        s.is_empty()
            || s.contains(['*', '?'])
            || s.chars().any(|c| c.is_control() || c.is_whitespace())
    };
    for binding in &qq.group_panels {
        if !qq.enabled || binding.adapter_id != adapter {
            return Err("qq.group_panels requires the enabled QQ adapter");
        }
        if binding.group_openids.is_empty()
            || binding
                .group_openids
                .iter()
                .any(|g| invalid(g) || !groups.insert(g))
        {
            return Err("qq.group_panels requires explicit, unique group OpenIDs");
        }
        if groups.len() > 20 * 999 {
            return Err("qq.group_panels exceeds the maximum of 19980 groups per application");
        }
        let mut names = BTreeSet::new();
        if !(1..=20).contains(&binding.commands.len())
            || binding.commands.iter().any(|c| {
                invalid(&c.plugin_id)
                    || invalid(&c.instance_id)
                    || invalid(&c.name)
                    || c.name.starts_with('/')
                    || !names.insert(&c.name)
            })
        {
            return Err(
                "qq.group_panels requires 1–20 distinct main commands with exact plugin and instance IDs",
            );
        }
    }
    Ok(())
}

fn desired(bindings: &[Binding], prefix: &str, catalog: &Catalog) -> Desired {
    let mut result = Desired::new();
    if prefix != "/" {
        return result;
    }
    for binding in bindings {
        let items: Vec<_> = binding
            .commands
            .iter()
            .filter_map(|selection| selected_item(selection, catalog))
            .collect();
        if !items.is_empty() {
            for group in &binding.group_openids {
                result.insert(group.clone(), items.clone());
            }
        }
    }
    result
}

fn selected_item(selection: &Selection, catalog: &Catalog) -> Option<PanelItem> {
    let command = catalog.iter().find(|(plugin, instance, c)| {
        plugin == &selection.plugin_id
            && instance == &selection.instance_id
            && c.name == selection.name
    });
    let Some((_, _, command)) = command else {
        warn!("QQ panel selection skipped: instance or command unavailable");
        return None;
    };
    let Some(panel) = &command.qq_group_panel else {
        warn!("QQ panel selection skipped: no panel declaration");
        return None;
    };
    if panel.only_admin {
        warn!(
            "QQ group administrators and Bot administrators are independent; visibility does not grant execution permission"
        );
    }
    Some(PanelItem {
        name: command.name.clone(),
        desc: panel
            .description
            .clone()
            .unwrap_or_else(|| command.description.clone()),
        only_admin: panel.only_admin,
        item_type: PanelItemType::Command,
        link: None,
    })
}

pub(crate) struct Publisher {
    pub app: Option<String>,
    pub api: Option<qqbot_protocol::OpenApiClient>,
    pub database: std::path::PathBuf,
    pub bindings: Vec<Binding>,
}

impl Publisher {
    pub(crate) async fn run(
        self,
        manager: crate::plugin_management::PluginManager,
        mut stop: bot_core::ShutdownSignal,
        timeout: std::time::Duration,
    ) {
        let mut signal = stop.clone();
        let publication = async {
            let mut delay = 1;
            while !signal.is_shutdown() {
                let result = self.publish(&manager, signal.clone()).await;
                if !matches!(&result, Err(sync::Failure::Store(e)) if matches!(e.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)))
                {
                    return result;
                }
                warn!("QQ panel journal busy; retrying from durable state");
                tokio::select! {
                    () = signal.cancelled() => break,
                    () = tokio::time::sleep(std::time::Duration::from_secs(delay)) => {},
                }
                delay = (delay * 2).min(60);
            }
            Ok(())
        };
        tokio::pin!(publication);
        let result = tokio::select! {
            biased;
            () = stop.cancelled() => {
                if tokio::time::timeout(timeout, &mut publication).await.is_err() {
                    warn!("QQ panel shutdown deadline reached; retaining outstanding intent");
                }
                return;
            }
            result = &mut publication => result,
        };
        if let Err(error) = result {
            warn!(%error,"QQ panel synchronization stopped");
        }
    }

    async fn publish(
        &self,
        manager: &crate::plugin_management::PluginManager,
        mut stop: bot_core::ShutdownSignal,
    ) -> Result<(), sync::Failure> {
        if !crate::config::persistent_panel_database(&self.database) {
            return Err(sync::Failure::Volatile);
        }
        let app_id = self.app.clone().unwrap_or_default();
        let mut journal = journal::Journal::open(&self.database, app_id.clone())?;
        if journal.other_apps()? {
            warn!(
                "QQ panels pending for a disconnected application; restore its credentials to clean up"
            );
        }
        let Some(api) = &self.api else { return Ok(()) };
        if self.bindings.is_empty() && journal.idle()? {
            return Ok(());
        }
        let _lease = writer_lock(&app_id).map_err(|_| sync::Failure::Conflict)?;
        let _database_lease = journal.lease()?;
        journal.stop = Some(stop.clone());
        let mut backoff = 1;
        let mut generation = manager
            .webhook_host()
            .map_err(|_| sync::Failure::Stale)?
            .panel_generation();
        while !stop.is_shutdown() {
            generation.borrow_and_update();
            let host = manager.webhook_host().map_err(|_| sync::Failure::Stale)?;
            if let Some(catalog) = host.panel_commands() {
                let target = desired(&self.bindings, &host.command_prefix(), &catalog);
                drop(host);
                tracing::debug!(groups = target.len(), "QQ panel synchronization pending");
                match sync::reconcile(api, &mut journal, &target, &generation).await {
                    Ok(()) => tracing::info!(groups = target.len(), "QQ panel API state verified"),
                    Err(sync::Failure::Stale) => continue,
                    // Partial means at least one verified change. Zero progress
                    // and ambiguous writes take the paused paths below.
                    Err(sync::Failure::Partial(missing)) => {
                        warn!(
                            missing,
                            "QQ panel batch incomplete; checking remaining targets"
                        );
                        tokio::select! {
                            () = stop.cancelled() => break,
                            () = tokio::time::sleep(std::time::Duration::from_secs(2)) => {},
                            _ = generation.changed() => {},
                        }
                        continue;
                    }
                    Err(ref failure) if retryable(failure) => {
                        let (sync::Failure::Read(e) | sync::Failure::Api(e)) = failure else {
                            unreachable!()
                        };
                        sync::report(e);
                        let pause = e
                            .retry_after()
                            .unwrap_or_default()
                            .max(std::time::Duration::from_secs(backoff));
                        backoff = (backoff * 2).min(60);
                        tokio::select! {
                            () = stop.cancelled() => break,
                            () = tokio::time::sleep(pause) => {},
                            _ = generation.changed(), if e.retry_after().is_none() => {},
                        }
                        continue;
                    }
                    Err(sync::Failure::Api(e) | sync::Failure::Read(e)) => {
                        sync::report(&e);
                        if let Some(delay) = e.retry_after() {
                            tokio::select! { () = stop.cancelled() => break, () = tokio::time::sleep(delay) => {} }
                        }
                    }
                    Err(sync::Failure::Store(ref e))
                        if matches!(
                            e.sqlite_error_code(),
                            Some(
                                rusqlite::ErrorCode::DatabaseBusy
                                    | rusqlite::ErrorCode::DatabaseLocked
                            )
                        ) =>
                    {
                        warn!("QQ panel journal busy; retaining writer leases");
                        tokio::select! {
                            () = stop.cancelled() => break,
                            () = tokio::time::sleep(std::time::Duration::from_secs(backoff)) => {},
                        }
                        backoff = (backoff * 2).min(60);
                        continue;
                    }
                    Err(error) => warn!(%error,"QQ panel synchronization paused"),
                }
            }
            backoff = 1;
            tokio::select! {
                () = stop.cancelled() => break,
                result = generation.changed() => if result.is_err() { break; },
            }
        }
        Ok(())
    }
}

fn retryable(failure: &sync::Failure) -> bool {
    use qqbot_protocol::ApiError;
    let (sync::Failure::Read(error) | sync::Failure::Api(error)) = failure else {
        return false;
    };
    match error {
        ApiError::Request(e) => matches!(failure, sync::Failure::Read(_)) || e.is_connect(),
        ApiError::Authentication(qqbot_protocol::AuthError::Request(_)) => true,
        ApiError::Authentication(qqbot_protocol::AuthError::HttpStatus { status }) => {
            status.is_server_error()
                || matches!(
                    *status,
                    reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::REQUEST_TIMEOUT
                )
        }
        ApiError::HttpStatus { status, .. } => {
            (matches!(failure, sync::Failure::Read(_)) && status.is_server_error())
                || matches!(
                    *status,
                    reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::REQUEST_TIMEOUT
                )
        }
        _ => false,
    }
}

// An abstract socket is released on process death and also excludes writers
// using another configuration or database on the same Linux host.
#[cfg(target_os = "linux")]
fn writer_lock(app: &str) -> std::io::Result<std::os::unix::net::UnixListener> {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener},
    };
    let name = format!(
        "bkmqb.panel.{}",
        crate::config::config_revision(app.as_bytes())
    );
    UnixListener::bind_addr(&SocketAddr::from_abstract_name(name)?)
}

// Use a host-local exclusive bind independent of user-specific temp paths.
// A port collision fails closed, leaving message dispatch unaffected.
#[cfg(not(target_os = "linux"))]
fn writer_lock(app: &str) -> std::io::Result<std::net::UdpSocket> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(app.as_bytes());
    let port = 49152 + u16::from_be_bytes([digest[0], digest[1]]) % 16384;
    std::net::UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, port))
}
