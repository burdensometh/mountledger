use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::model::{
    LedgerError, Mount, MountId, MountState, OperationId, OperationKey, OperationRecord,
    PeerGroupId, Propagation, State,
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
    state
        .mounts
        .get_mut(&mount_id)
        .expect("mount checked")
        .propagation = Propagation::Shared(group);
    Ok(group)
}

pub fn make_slave(state: &mut State, mount_id: MountId, master: PeerGroupId) -> Result<(), LedgerError> {
    if !state
        .mounts
        .values()
        .any(|mount| mount.propagation == Propagation::Shared(master))
    {
        return Err(LedgerError::Command(format!("master peer group {master} not found")));
    }
    state
        .mounts
        .get_mut(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?
        .propagation = Propagation::Slave { master };
    Ok(())
}

pub fn make_private(state: &mut State, mount_id: MountId) -> Result<(), LedgerError> {
    state
        .mounts
        .get_mut(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?
        .propagation = Propagation::Private;
    Ok(())
}

fn downstream_groups(state: &State, root: PeerGroupId) -> Vec<PeerGroupId> {
    let mut result = Vec::new();
    let mut queue = VecDeque::from([root]);
    let mut seen = BTreeSet::new();
    while let Some(group) = queue.pop_front() {
        if !seen.insert(group) {
            continue;
        }
        result.push(group);
        for mount in state.mounts.values() {
            if mount.propagation == (Propagation::Slave { master: group }) {
                if let Propagation::Shared(child_group) = mount.propagation {
                    queue.push_back(child_group);
                }
            }
        }
    }
    result
}

fn receivers(state: &State, source_parent: MountId) -> Result<Vec<MountId>, LedgerError> {
    let source = state
        .mounts
        .get(&source_parent)
        .ok_or(LedgerError::MountNotFound(source_parent))?;
    let mut targets = BTreeSet::from([source_parent]);
    if let Propagation::Shared(group) = source.propagation {
        for mount in state.mounts.values() {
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
        let _ = downstream_groups(state, group);
    }
    Ok(targets.into_iter().collect())
}

pub fn mount(
    state: &mut State,
    namespace: u64,
    path: &str,
    fs_key: &str,
    read_only: bool,
    propagation: Propagation,
    operation: &str,
) -> Result<Vec<MountId>, LedgerError> {
    let key = OperationKey { namespace, operation: operation.to_string() };
    if let Some(record) = state.operations.get(&key) {
        // A retry must be byte-for-byte the same request. Reusing an operation
        // number for different content is rejected rather than returning the
        // previous mounts. The scope is per namespace: another namespace's
        // same-numbered operation never reaches this lookup.
        let same_path = tree::normalize(path).map(|value| value == record.path).unwrap_or(false);
        let same_content = same_path
            && record.fs_key == fs_key
            && record.read_only == read_only
            && record.propagation == propagation;
        if !same_content {
            return Err(LedgerError::OperationConflict {
                namespace,
                operation: operation.to_string(),
            });
        }
        return Ok(record.mounts.clone());
    }
    let normalized = tree::normalize(path)?;
    let (parent_path, name) = tree::split_parent(&normalized)?;
    let source_parent = tree::resolve(state, namespace, &parent_path)?;
    if state.mounts[&source_parent].read_only {
        return Err(LedgerError::ReadOnlyParent(source_parent));
    }
    if tree::resolve(state, namespace, &normalized).is_ok() {
        return Err(LedgerError::PathExists { namespace, path: normalized.clone() });
    }
    let event = MountEvent {
        operation: operation.to_string(),
        source_parent,
        name,
        fs_key: fs_key.to_string(),
        read_only,
        propagation,
    };
    let targets = receivers(state, source_parent)?;
    let original = state.clone();
    let mut created = Vec::new();
    for (index, parent) in targets.into_iter().enumerate() {
        if state.failpoints.contains("propagation.after_first") && index == 1 {
            *state = original;
            return Err(LedgerError::Failed("propagation.after_first".to_string()));
        }
        let parent_mount = state.mounts[&parent].clone();
        if state.mounts.values().any(|mount| {
            mount.parent == Some(parent)
                && mount.name == event.name
                && mount.state == MountState::Visible
        }) {
            *state = original;
            return Err(LedgerError::PathExists {
                namespace: parent_mount.namespace,
                path: format!("{}/{}", tree::path_of(state, parent)?.trim_end_matches('/'), event.name),
            });
        }
        let id = state.next_mount;
        state.next_mount += 1;
        let target_read_only = event.read_only || parent_mount.read_only;
        state.mounts.insert(
            id,
            Mount {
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
                origin: if parent == source_parent { None } else { created.first().copied() },
            },
        );
        created.push(id);
    }
    state.operations.insert(
        key.clone(),
        OperationRecord {
            namespace,
            operation: key.operation,
            mounts: created.clone(),
            path: normalized,
            fs_key: fs_key.to_string(),
            read_only,
            propagation,
        },
    );
    Ok(created)
}

pub fn corresponding_mounts(state: &State, source: MountId) -> Result<Vec<MountId>, LedgerError> {
    let source_mount = state
        .mounts
        .get(&source)
        .ok_or(LedgerError::MountNotFound(source))?;
    let source_parent = source_mount.parent.ok_or(LedgerError::RootUnmount)?;
    let parents = receivers(state, source_parent)?;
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
        output.entry(mount.propagation.encode()).or_default().push(mount.id);
    }
    output
}

