//! A live catalog for panel consumers, shared across copy-on-write Host clones.

use super::{CommandDeclaration, PluginInstanceState, RegisteredPlugin, StaticPluginHost};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::watch;

#[derive(Default)]
struct Registry {
    plugins: Vec<Weak<RegisteredPlugin>>,
    transitions: usize,
    shutdown: bool,
}

pub(super) struct PanelCatalog {
    registry: Mutex<Registry>,
    generation: watch::Sender<u64>,
}

impl Default for PanelCatalog {
    fn default() -> Self {
        Self {
            registry: Mutex::default(),
            generation: watch::Sender::new(0),
        }
    }
}

impl PanelCatalog {
    pub(super) fn changed(&self) {
        self.generation
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    fn update(&self, change: impl FnOnce(&mut Registry)) {
        change(
            &mut self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        self.changed();
    }

    // Track membership separately from the dispatch snapshot. A subscriber
    // may predate a new registration, upgrade or uninstall. Weak references
    // avoid keeping retired guests alive or creating cycles with the Host.
    pub(super) fn register(&self, plugin: &Arc<RegisteredPlugin>) {
        self.update(|registry| registry.plugins.push(Arc::downgrade(plugin)));
    }

    pub(super) fn replace(&self, old: &Arc<RegisteredPlugin>, new: &Arc<RegisteredPlugin>) {
        self.update(|registry| {
            if let Some(slot) = registry
                .plugins
                .iter_mut()
                .find(|slot| slot.as_ptr() == Arc::as_ptr(old))
            {
                *slot = Arc::downgrade(new);
            }
        });
    }

    pub(super) fn unregister(&self, plugin: &RegisteredPlugin) {
        let mut registry = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = registry
            .plugins
            .iter()
            .position(|slot| std::ptr::eq(slot.as_ptr(), plugin))
        {
            registry.plugins.remove(index);
            drop(registry);
            self.changed();
        }
    }

    pub(super) fn begin(&self) {
        self.update(|registry| registry.transitions += 1);
    }

    pub(super) fn finish(&self) {
        self.update(|registry| registry.transitions -= 1);
    }

    pub(super) fn shutdown(&self) {
        self.update(|registry| registry.shutdown = true);
    }
}

impl Drop for RegisteredPlugin {
    fn drop(&mut self) {
        // A temporary Host clone may have been the only owner of this registration.
        self.panels.unregister(self);
    }
}

impl StaticPluginHost {
    /// Subscribe before taking the first snapshot. Copy the generation out of
    /// the receiver and release the borrow before calling back into the Host.
    #[must_use]
    pub fn panel_generation(&self) -> watch::Receiver<u64> {
        self.panels.generation.subscribe()
    }

    /// Returns plugin ID, instance ID and primary command in registration order.
    /// The caller selects panel declarations and checks the current prefix.
    /// Start consuming only after startup has loaded every configured instance.
    /// A missing snapshot must never be interpreted as a request to withdraw.
    #[must_use]
    pub fn panel_commands(&self) -> Option<Vec<(String, String, CommandDeclaration)>> {
        let generation = *self.panels.generation.borrow();
        let registry = self.panels.registry.lock().ok()?;
        if registry.shutdown || registry.transitions != 0 {
            return None;
        }
        let plugins = registry
            .plugins
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        drop(registry);
        let mut commands = Vec::new();
        let mut instances = HashSet::new();
        for plugin in &plugins {
            // Independent dispatch snapshots can register the same instance.
            // Never let registration order decide which declaration is published.
            if !instances.insert(&plugin.instance_id) {
                return None;
            }
            match plugin.state().ok()? {
                PluginInstanceState::Draining => return None,
                PluginInstanceState::Disabled | PluginInstanceState::Stopped => continue,
                PluginInstanceState::Ready => {}
            }
            if !plugin
                .manifest
                .requested_capabilities()
                .is_subset(&plugin.granted_capabilities)
            {
                continue;
            }
            commands.extend(plugin.manifest.commands.iter().map(|command| {
                (
                    plugin.manifest.id.to_string(),
                    plugin.instance_id.clone(),
                    command.clone(),
                )
            }));
        }
        (generation == *self.panels.generation.borrow()).then_some(commands)
    }
}
