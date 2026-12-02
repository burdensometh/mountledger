use std::collections::{BTreeMap, BTreeSet};

use crate::model::{
    LedgerError, Mount, MountId, MountState, OperationId, OperationRecord, PeerGroupId,
    Propagation, State,
};
use crate::tree;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEvent {
    pub operation: OperationId,
    pub source_parent: MountId,
    pub name: String,
    pub fs_key: String,
    pub read_only: bool,
    pub propagation: Propagation,
}

fn allocate_peer(state: &mut State) -> PeerGroupId {
    let peer = state.next_peer;
    state.next_peer += 1;
    peer
}

// ---------------------------------------------------------------------------
// Derived index maintenance
// ---------------------------------------------------------------------------

/// Add every visible mount's propagation role and child-name entry to the
/// derived indexes. Used once after a checkpoint is decoded.
pub fn rebuild_indexes(state: &mut State) {
    state.peer_members.clear();
    state.slave_members.clear();
    state.child_by_name.clear();
    let visible: Vec<Mount> = state
        .mounts
        .values()
        .filter(|mount| mount.state == MountState::Visible)
        .cloned()
        .collect();
    for mount in visible {
        index_mount(state, &mount);
    }
}

/// Insert one visible mount into the propagation and child-name indexes.
pub fn index_mount(state: &mut State, mount: &Mount) {
    debug_assert_eq!(mount.state, MountState::Visible);
    match mount.propagation {
        Propagation::Shared(group) => {
            state
                .peer_members
                .entry(group)
                .or_default()
                .insert(mount.id);
        }
        Propagation::Slave { master } => {
            state
                .slave_members
                .entry(master)
                .or_default()
                .insert(mount.id);
        }
        Propagation::Private => {}
    }
    if let Some(parent) = mount.parent {
        state
            .child_by_name
            .entry(parent)
            .or_default()
            .insert(mount.name.clone(), mount.id);
    }
}

/// Remove one mount from the propagation and child-name indexes. Idempotent:
/// detached mounts are no longer indexed, so repeated removal is a no-op.
pub fn unindex_mount(state: &mut State, mount_id: MountId) {
    let Some(mount) = state.mounts.get(&mount_id).cloned() else {
        prune_indexes(state, mount_id, None);
        return;
    };
    match mount.propagation {
        Propagation::Shared(group) => {
            prune_indexes(state, mount_id, Some(group));
        }
        Propagation::Slave { master } => {
            if let Some(members) = state.slave_members.get_mut(&master) {
                members.remove(&mount_id);
                if members.is_empty() {
                    state.slave_members.remove(&master);
                }
            }
        }
        Propagation::Private => {}
    }
    if let Some(parent) = mount.parent {
        if let Some(siblings) = state.child_by_name.get_mut(&parent) {
            if siblings.remove(&mount.name).is_some() && siblings.is_empty() {
                state.child_by_name.remove(&parent);
            }
        }
    }
}

fn prune_indexes(state: &mut State, mount_id: MountId, shared_group: Option<PeerGroupId>) {
    if let Some(group) = shared_group {
        if let Some(members) = state.peer_members.get_mut(&group) {
            members.remove(&mount_id);
            if members.is_empty() {
                state.peer_members.remove(&group);
            }
        }
    } else {
        state.peer_members.values_mut().for_each(|members| {
            members.remove(&mount_id);
        });
        state.peer_members.retain(|_, members| !members.is_empty());
    }
    state.slave_members.values_mut().for_each(|members| {
        members.remove(&mount_id);
    });
    state.slave_members.retain(|_, members| !members.is_empty());
    state.child_by_name.values_mut().for_each(|siblings| {
        if let Some(name) = siblings
            .iter()
            .find_map(|(name, id)| (*id == mount_id).then(|| name.clone()))
        {
            siblings.remove(&name);
        }
    });
    state
        .child_by_name
        .retain(|_, siblings| !siblings.is_empty());
}

/// O(group size) indexed lookup of every mount that must receive an event
/// propagated below `source_parent`. Each inspection of a candidate mount is
/// charged to `state.propagation_inspections`; mounts belonging to unrelated
/// peer/slave groups are never touched.
pub fn resolve_receivers(
    state: &mut State,
    source_parent: MountId,
) -> Result<Vec<MountId>, LedgerError> {
    let role = state
        .mounts
        .get(&source_parent)
        .ok_or(LedgerError::MountNotFound(source_parent))?
        .propagation;
    let mut targets = BTreeSet::new();
    targets.insert(source_parent);
    state.propagation_inspections += 1;
    if let Propagation::Shared(group) = role {
        if let Some(peers) = state.peer_members.get(&group) {
            state.propagation_inspections += peers.len() as u64;
            targets.extend(peers.iter().copied());
        }
        if let Some(slaves) = state.slave_members.get(&group) {
            state.propagation_inspections += slaves.len() as u64;
            targets.extend(slaves.iter().copied());
        }
    }
    Ok(targets.into_iter().collect())
}

/// Full-table reference implementation of receiver resolution: scans every
/// visible mount exactly once and never consults the derived indexes. Used by
/// tests and by recovery checks to prove the indexed receiver set matches what
/// a complete scan of the mount table would produce.
pub fn reference_receivers(
    state: &State,
    source_parent: MountId,
) -> Result<Vec<MountId>, LedgerError> {
    let source = state
        .mounts
        .get(&source_parent)
        .ok_or(LedgerError::MountNotFound(source_parent))?;
    let mut targets = BTreeSet::from([source_parent]);
    if let Propagation::Shared(group) = source.propagation {
        for mount in state.mounts.values() {
            if mount.state != MountState::Visible {
                continue;
            }
            match mount.propagation {
                Propagation::Shared(peer) if peer == group => {
                    targets.insert(mount.id);
                }
                Propagation::Slave { master } if master == group => {
                    targets.insert(mount.id);
                }
                _ => {}
            }
        }
    }
    Ok(targets.into_iter().collect())
}

fn visible_sibling_exists(state: &State, parent: MountId, name: &str) -> bool {
    state
        .child_by_name
        .get(&parent)
        .is_some_and(|siblings| siblings.contains_key(name))
}

// ---------------------------------------------------------------------------
// Propagation role changes
// ---------------------------------------------------------------------------

pub fn make_shared(state: &mut State, mount_id: MountId) -> Result<PeerGroupId, LedgerError> {
    let existing = state
        .mounts
        .get(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?
        .propagation;
    if let Propagation::Shared(group) = existing {
        return Ok(group);
    }
    let group = allocate_peer(state);
    let mount = state
        .mounts
        .get_mut(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?;
    mount.propagation = Propagation::Shared(group);
    if mount.state == MountState::Visible {
        state
            .peer_members
            .entry(group)
            .or_default()
            .insert(mount_id);
        if let Propagation::Slave { master } = existing {
            if let Some(members) = state.slave_members.get_mut(&master) {
                members.remove(&mount_id);
                if members.is_empty() {
                    state.slave_members.remove(&master);
                }
            }
        }
    }
    Ok(group)
}

pub fn make_slave(
    state: &mut State,
    mount_id: MountId,
    master: PeerGroupId,
) -> Result<(), LedgerError> {
    if !state
        .peer_members
        .get(&master)
        .is_some_and(|members| !members.is_empty())
    {
        return Err(LedgerError::Command(format!(
            "master peer group {master} not found"
        )));
    }
    let previous = state
        .mounts
        .get(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?
        .propagation;
    let mount = state
        .mounts
        .get_mut(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?;
    mount.propagation = Propagation::Slave { master };
    if mount.state == MountState::Visible {
        state
            .slave_members
            .entry(master)
            .or_default()
            .insert(mount_id);
        if let Propagation::Shared(group) = previous {
            if let Some(members) = state.peer_members.get_mut(&group) {
                members.remove(&mount_id);
                if members.is_empty() {
                    state.peer_members.remove(&group);
                }
            }
        }
    }
    Ok(())
}

pub fn make_private(state: &mut State, mount_id: MountId) -> Result<(), LedgerError> {
    let previous = state
        .mounts
        .get(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?
        .propagation;
    let mount = state
        .mounts
        .get_mut(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?;
    mount.propagation = Propagation::Private;
    if mount.state == MountState::Visible {
        match previous {
            Propagation::Shared(group) => {
                if let Some(members) = state.peer_members.get_mut(&group) {
                    members.remove(&mount_id);
                    if members.is_empty() {
                        state.peer_members.remove(&group);
                    }
                }
            }
            Propagation::Slave { master } => {
                if let Some(members) = state.slave_members.get_mut(&master) {
                    members.remove(&mount_id);
                    if members.is_empty() {
                        state.slave_members.remove(&master);
                    }
                }
            }
            Propagation::Private => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Mount propagation
// ---------------------------------------------------------------------------

pub fn mount(
    state: &mut State,
    namespace: u64,
    path: &str,
    fs_key: &str,
    read_only: bool,
    propagation: Propagation,
    operation: &str,
) -> Result<Vec<MountId>, LedgerError> {
    if let Some(record) = state.operations.get(operation) {
        return Ok(record.mounts.clone());
    }
    let (parent_path, name) = tree::split_parent(path)?;
    let source_parent = tree::resolve(state, namespace, &parent_path)?;
    if state.mounts[&source_parent].read_only {
        return Err(LedgerError::ReadOnlyParent(source_parent));
    }
    if tree::resolve(state, namespace, path).is_ok() {
        return Err(LedgerError::PathExists {
            namespace,
            path: tree::normalize(path)?,
        });
    }
    let event = MountEvent {
        operation: operation.to_string(),
        source_parent,
        name,
        fs_key: fs_key.to_string(),
        read_only,
        propagation,
    };
    let targets = resolve_receivers(state, source_parent)?;
    let original = state.clone();
    let mut created = Vec::new();
    for (index, parent) in targets.into_iter().enumerate() {
        if state.failpoints.contains("propagation.after_first") && index == 1 {
            *state = original;
            return Err(LedgerError::Failed("propagation.after_first".to_string()));
        }
        let parent_mount = state.mounts[&parent].clone();
        if visible_sibling_exists(state, parent, &event.name) {
            *state = original;
            return Err(LedgerError::PathExists {
                namespace: parent_mount.namespace,
                path: format!(
                    "{}/{}",
                    tree::path_of(state, parent)?.trim_end_matches('/'),
                    event.name
                ),
            });
        }
        let id = state.next_mount;
        state.next_mount += 1;
        let target_read_only = event.read_only || parent_mount.read_only;
        let new_mount = Mount {
            id,
            namespace: parent_mount.namespace,
            parent: Some(parent),
            name: event.name.clone(),
            fs_key: event.fs_key.clone(),
            read_only: target_read_only,
            propagation: event.propagation,
            state: MountState::Visible,
            refs: 0,
            generation: 1,
            origin: if parent == source_parent {
                None
            } else {
                created.first().copied()
            },
        };
        state.mounts.insert(id, new_mount.clone());
        index_mount(state, &new_mount);
        created.push(id);
    }
    state.operations.insert(
        operation.to_string(),
        OperationRecord {
            operation: operation.to_string(),
            mounts: created.clone(),
        },
    );
    Ok(created)
}

pub fn corresponding_mounts(
    state: &mut State,
    source: MountId,
) -> Result<Vec<MountId>, LedgerError> {
    let source_mount = state
        .mounts
        .get(&source)
        .ok_or(LedgerError::MountNotFound(source))?
        .clone();
    let source_parent = source_mount.parent.ok_or(LedgerError::RootUnmount)?;
    let parents = resolve_receivers(state, source_parent)?;
    let mut result = Vec::new();
    for parent in parents {
        if let Some(mount) = state.mounts.values().find(|mount| {
            mount.parent == Some(parent)
                && mount.name == source_mount.name
                && mount.fs_key == source_mount.fs_key
                && mount.state == MountState::Visible
        }) {
            result.push(mount.id);
        }
    }
    result.sort_unstable();
    result.dedup();
    Ok(result)
}

pub fn propagation_summary(state: &State) -> BTreeMap<String, Vec<MountId>> {
    let mut output = BTreeMap::<String, Vec<MountId>>::new();
    for mount in state.mounts.values() {
        output
            .entry(mount.propagation.encode())
            .or_default()
            .push(mount.id);
    }
    output
}
