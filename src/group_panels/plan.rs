use super::{Desired, Groups, PanelItem};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Owned {
    pub id: String,
    pub items: Vec<PanelItem>,
    pub groups: Groups,
}
pub(super) type Inventory = BTreeMap<String, Owned>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) enum Change {
    Create(Vec<PanelItem>, Groups),
    Replace(Vec<PanelItem>),
    Add(Groups),
    Remove(Groups),
    Migrate(Groups),
    Delete,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Step {
    pub marker: String,
    pub change: Change,
}

fn batches(steps: &mut Vec<Step>, marker: &str, groups: Groups, change: fn(Groups) -> Change) {
    for batch in groups.into_iter().collect::<Vec<_>>().chunks(20) {
        steps.push(Step {
            marker: marker.into(),
            change: change(batch.iter().cloned().collect()),
        });
    }
}

// Reserve unchanged memberships before filling spare slots. No write may start
// until the temporary space for every new destination has been accounted for.
#[cfg(test)]
pub(super) fn plan(
    old: &Inventory,
    desired: &Desired,
    total: usize,
) -> Result<Vec<Step>, (usize, usize)> {
    plan_moves(old, desired, total, &BTreeMap::new())
}

pub(super) fn plan_moves(
    old: &Inventory,
    desired: &Desired,
    total: usize,
    moves: &BTreeMap<String, Groups>,
) -> Result<Vec<Step>, (usize, usize)> {
    let mut distinct = Vec::new();
    for items in desired.values() {
        if !distinct.contains(&items) {
            distinct.push(items);
            if distinct.len() > 20 {
                return Err((
                    distinct.len().saturating_sub(old.len()),
                    20_usize.saturating_sub(total),
                ));
            }
        }
    }
    let mut slots = assign(old, desired, moves, false);
    let result = build(old, desired, total, moves, &slots);
    if result.is_ok() {
        return result;
    }
    // When space is tight, keep complete groups of commands together
    // through coordinated replacements, and finish migrations before new binds.
    slots = assign(old, desired, moves, true);
    if let Ok(steps) = build(old, desired, total, moves, &slots) {
        return Ok(steps);
    }
    let before = slots.clone();
    compact(&mut slots, old, desired, moves);
    if slots == before {
        return result;
    }
    build(old, desired, total, moves, &slots)
}

fn build(
    old: &Inventory,
    desired: &Desired,
    total: usize,
    moves: &BTreeMap<String, Groups>,
    slots: &Inventory,
) -> Result<Vec<Step>, (usize, usize)> {
    let mut steps = Vec::new();
    let mut retire = Vec::new();
    let mut outgoing = BTreeMap::new();
    let free = 20_usize.saturating_sub(total);
    for (marker, previous) in old {
        let slot = &slots[marker];
        if slot.groups.is_empty() {
            let delete = Step {
                marker: marker.clone(),
                change: Change::Delete,
            };
            let mut waiting = moves.get(marker).cloned().unwrap_or_default();
            waiting.extend(previous.groups.iter().cloned());
            waiting.retain(|g| desired.contains_key(g));
            retire.push((delete, waiting.clone()));
            if waiting.is_empty() {
                continue;
            }
        }
        let (moving, removed): (Groups, Groups) = previous
            .groups
            .difference(&slot.groups)
            .cloned()
            .partition(|g| desired.contains_key(g));
        batches(&mut steps, marker, removed, Change::Remove);
        if previous.items != slot.items {
            steps.push(Step {
                marker: marker.clone(),
                change: Change::Replace(slot.items.clone()),
            });
        }
        outgoing.insert(marker, moving);
    }
    // Fill existing destinations first. Sources can be reclaimed only after
    // every migrating member has reached a verified destination.
    for (marker, slot) in ordered(old, slots, &retire, free)? {
        let previous = old.get(marker);
        if previous.is_none() {
            retire.retain(|(step, waiting)| {
                if waiting.is_empty() {
                    steps.push(step.clone());
                    false
                } else {
                    true
                }
            });
        }
        for (_, waiting) in &mut retire {
            waiting.retain(|g| !slot.groups.contains(g));
        }
        let additions = previous.map_or_else(|| slot.groups.clone(), |p| &slot.groups - &p.groups);
        let mut size = slot.groups.len() - additions.len();
        for (index, batch) in additions
            .into_iter()
            .collect::<Vec<_>>()
            .chunks(20)
            .enumerate()
        {
            let targets: Groups = batch.iter().cloned().collect();
            size += targets.len();
            // Release only this batch and any space needed for a full-panel swap.
            for (&source, departing) in &mut outgoing {
                let release = if source == marker {
                    departing
                        .iter()
                        .take((size + departing.len()).saturating_sub(999))
                        .cloned()
                        .collect()
                } else {
                    &*departing & &targets
                };
                departing.retain(|g| !release.contains(g));
                batches(&mut steps, source, release, Change::Migrate);
            }
            let change = if previous.is_none() && index == 0 {
                Change::Create(slot.items.clone(), targets)
            } else {
                Change::Add(targets)
            };
            steps.push(Step {
                marker: marker.clone(),
                change,
            });
        }
    }
    steps.extend(retire.into_iter().map(|(step, _)| step));
    Ok(steps)
}

fn assign(
    old: &Inventory,
    desired: &Desired,
    moves: &BTreeMap<String, Groups>,
    tight: bool,
) -> Inventory {
    let mut slots = old.clone();
    for (marker, panel) in old {
        let mut items = &panel.items;
        // A verified detach can leave only the journal linking a group to this source.
        let pending = moves
            .get(marker)
            .filter(|_| tight || !panel.groups.is_empty());
        let mut surviving = panel
            .groups
            .iter()
            .chain(pending.into_iter().flatten())
            .filter_map(|g| desired.get(g));
        if let Some(next) = surviving.next() {
            let capacity = |content| slots.values().filter(|p| &p.items == content).count() * 999;
            let demand = |content| desired.values().filter(|v| *v == content).count();
            if next != items
                && surviving.all(|other| other == next)
                && (tight
                    || (demand(next) > capacity(next) && demand(items) <= capacity(items) - 999))
            {
                items = next;
            }
        }
        let groups = panel
            .groups
            .iter()
            .filter(|g| desired.get(*g) == Some(items))
            .cloned()
            .collect();
        slots.insert(
            marker.clone(),
            Owned {
                id: panel.id.clone(),
                items: items.clone(),
                groups,
            },
        );
    }
    let retained: Groups = slots
        .values()
        .flat_map(|s| s.groups.iter().cloned())
        .collect();
    let mut pending: Vec<_> = desired.iter().collect();
    if tight {
        pending.sort_by_key(|(g, _)| {
            !old.values().any(|p| p.groups.contains(*g))
                && !moves.values().any(|batch| batch.contains(*g))
        });
    }
    for (group, items) in pending {
        if retained.contains(group) {
            continue;
        }
        if let Some(slot) = slots
            .values_mut()
            .find(|s| &s.items == items && s.groups.len() < 999)
        {
            slot.groups.insert(group.clone());
        } else {
            let marker = format!("bkmqb-{}", uuid::Uuid::new_v4());
            slots.insert(
                marker,
                Owned {
                    id: String::new(),
                    items: items.clone(),
                    groups: Groups::from([group.clone()]),
                },
            );
        }
    }
    slots
}

// Each bit represents one of at most twenty new destinations. The available
// space depends only on the completed set, so failed sets need no second visit.
fn schedule(
    n: usize,
    free: usize,
    masks: &[u32],
    done: u32,
    order: &mut Vec<usize>,
    visited: &mut std::collections::HashSet<u32>,
) -> bool {
    if order.len() == n {
        return true;
    }
    if !visited.insert(done)
        || free + masks.iter().filter(|mask| **mask & !done == 0).count() <= order.len()
    {
        return false;
    }
    for i in 0..n {
        if done & (1 << i) == 0 {
            order.push(i);
            if schedule(n, free, masks, done | (1 << i), order, visited) {
                return true;
            }
            order.pop();
        }
    }
    false
}

// Avoid disturbing stable memberships unless they prevent publication.
fn compact(
    slots: &mut Inventory,
    old: &Inventory,
    desired: &Desired,
    moves: &BTreeMap<String, Groups>,
) {
    let mut sources: Vec<_> = slots
        .iter()
        .filter(|(m, _)| old.contains_key(*m))
        .map(|(m, p)| {
            // Free panels whose members can all move to existing destinations first.
            let waiting = old[m]
                .groups
                .iter()
                .chain(moves.get(m).into_iter().flatten())
                .filter_map(|g| desired.get(g))
                .any(|items| {
                    !slots
                        .values()
                        .any(|dest| !dest.id.is_empty() && &dest.items == items)
                });
            (waiting, p.groups.len(), m.clone())
        })
        .collect();
    sources.sort();
    for (_, _, marker) in sources {
        let source = &slots[&marker];
        if source.groups.is_empty() || source.id.is_empty() {
            continue;
        }
        let items = source.items.clone();
        let room: usize = slots
            .iter()
            .filter(|(m, p)| **m != marker && p.items == items && !p.groups.is_empty())
            .map(|(_, p)| 999 - p.groups.len())
            .sum();
        if room < source.groups.len() {
            continue;
        }
        let mut groups = std::mem::take(&mut slots.get_mut(&marker).unwrap().groups).into_iter();
        for slot in slots
            .values_mut()
            .filter(|p| p.items == items && !p.groups.is_empty())
        {
            slot.groups
                .extend(groups.by_ref().take(999 - slot.groups.len()));
        }
    }
}

fn ordered<'a>(
    old: &Inventory,
    slots: &'a Inventory,
    retire: &[(Step, Groups)],
    free: usize,
) -> Result<Vec<(&'a String, &'a Owned)>, (usize, usize)> {
    let needed = slots.len() - old.len();
    let mut destinations: Vec<_> = slots
        .iter()
        .filter(|(key, _)| !old.contains_key(*key))
        .collect();
    destinations.sort_by_key(|(_, slot)| slot.groups.first());
    let masks: Vec<_> = retire
        .iter()
        .map(|(_, waiting)| {
            destinations
                .iter()
                .take(20)
                .enumerate()
                .fold(0u32, |mask, (i, (_, slot))| {
                    if slot.groups.is_disjoint(waiting) {
                        mask
                    } else {
                        mask | (1 << i)
                    }
                })
        })
        .collect();
    let mut order = Vec::new();
    if needed > free + retire.len()
        || needed > 20
        || !schedule(
            needed,
            free,
            &masks,
            0,
            &mut order,
            &mut std::collections::HashSet::new(),
        )
    {
        return Err((needed, free + masks.iter().filter(|m| **m == 0).count()));
    }
    let existing = slots.iter().filter(|(key, _)| old.contains_key(*key));
    let new = order.into_iter().map(|i| destinations[i]);
    if needed <= free {
        // Migrate into available new panels before backfilling their sources.
        return Ok(new.chain(existing).collect());
    }
    Ok(existing.chain(new).collect())
}
