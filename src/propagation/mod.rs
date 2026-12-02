use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::model::{
    LedgerError, Mount, MountId, MountState, OperationId, OperationRecord, PeerGroupId, Propagation,
    State,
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

fn group_exists(state: &State, group: PeerGroupId) -> bool {
    state
        .mounts
        .values()
        .any(|mount| mount.propagation.group() == Some(group))
}

/// Slave edges run from the slave's own group toward its master group.
/// Returns true when `master` already reaches `group` (including equality):
/// adding an edge `group -> master` would then close a cycle.
fn reaches_group(state: &State, start: PeerGroupId, target: PeerGroupId) -> bool {
    let mut queue = VecDeque::from([start]);
    let mut seen = BTreeSet::from([start]);
    while let Some(current) = queue.pop_front() {
        if current == target {
            return true;
        }
        for mount in state.mounts.values() {
            if let Propagation::Slave {
                group: slave_group,
                master: slave_master,
            } = mount.propagation
            {
                if slave_group == current && seen.insert(slave_master) {
                    queue.push_back(slave_master);
                }
            }
        }
    }
    false
}

pub fn make_slave(
    state: &mut State,
    mount_id: MountId,
    master: PeerGroupId,
) -> Result<PeerGroupId, LedgerError> {
    if !group_exists(state, master) {
        return Err(LedgerError::Command(format!(
            "master peer group {master} not found"
        )));
    }
    let current = state
        .mounts
        .get(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?
        .propagation;
    // A private mount would receive a freshly allocated group; compute its
    // prospective id without mutating state so validation stays side-effect
    // free and a rejected relation leaves the graph and counters untouched.
    let prospective_group = current.group().unwrap_or(state.next_peer);
    if reaches_group(state, master, prospective_group) {
        return Err(LedgerError::PropagationCycle {
            master,
            group: prospective_group,
        });
    }
    let group = match current {
        Propagation::Shared(group) | Propagation::Slave { group, .. } => group,
        Propagation::Private => allocate_peer(state),
    };
    state
        .mounts
        .get_mut(&mount_id)
        .expect("mount checked")
        .propagation = Propagation::Slave { group, master };
    Ok(group)
}

pub fn make_private(state: &mut State, mount_id: MountId) -> Result<(), LedgerError> {
    state
        .mounts
        .get_mut(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?
        .propagation = Propagation::Private;
    Ok(())
}

/// All mounts that must receive an event originating at `source_parent`.
///
/// The walk starts at the source mount's own peer group (if any) and then
/// crosses slave edges group by group, in the master -> slave direction. A
/// group-level `visited` set guarantees that:
/// - every level of a multi-level slave chain is reached exactly once;
/// - a group reached through several converging paths (diamond) is expanded
///   only once, so each receiving mount instance is created once;
/// - a cyclic graph, if one ever slipped past `make_slave`, could not loop.
fn receivers(state: &State, source_parent: MountId) -> Result<BTreeSet<MountId>, LedgerError> {
    let source = state
        .mounts
        .get(&source_parent)
        .ok_or(LedgerError::MountNotFound(source_parent))?;
    let mut targets = BTreeSet::from([source_parent]);
    let root_group = match source.propagation {
        Propagation::Private => return Ok(targets),
        Propagation::Shared(group) | Propagation::Slave { group, .. } => group,
    };
    let mut queue = VecDeque::from([root_group]);
    let mut visited = BTreeSet::from([root_group]);
    while let Some(group) = queue.pop_front() {
        for mount in state.mounts.values() {
            match mount.propagation {
                Propagation::Shared(peer) if peer == group => {
                    targets.insert(mount.id);
                }
                Propagation::Slave {
                    group: slave_group,
                    master,
                } if master == group => {
                    targets.insert(mount.id);
                    if visited.insert(slave_group) {
                        queue.push_back(slave_group);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(targets)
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
        let mut target_propagation = event.propagation;
        if let Propagation::Slave { group: 0, master } = target_propagation {
            target_propagation = Propagation::Slave {
                group: allocate_peer(state),
                master,
            };
        }
        state.mounts.insert(
            id,
            Mount {
                id,
                namespace: parent_mount.namespace,
                parent: Some(parent),
                name: event.name.clone(),
                fs_key: event.fs_key.clone(),
                read_only: target_read_only,
                propagation: target_propagation,
                state: MountState::Visible,
                refs: 0,
                generation: 1,
                origin: if parent == source_parent { None } else { created.first().copied() },
            },
        );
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

