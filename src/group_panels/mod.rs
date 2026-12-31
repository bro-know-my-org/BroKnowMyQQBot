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
