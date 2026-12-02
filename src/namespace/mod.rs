use std::collections::{BTreeMap, BTreeSet};

use crate::model::{
    LedgerError, Mount, MountId, MountState, Namespace, NamespaceId, PeerGroupId, Propagation, State,
};
use crate::tree;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneMode {
    Shared,
    Private,
}

impl CloneMode {
    pub fn decode(value: &str) -> Result<Self, LedgerError> {
        match value {
            "shared" => Ok(Self::Shared),
            "private" => Ok(Self::Private),
            _ => Err(LedgerError::Command(format!("unknown clone mode {value}"))),
        }
    }
}

pub fn namespace_by_name(state: &State, name: &str) -> Result<NamespaceId, LedgerError> {
    state
        .namespaces
        .values()
        .find(|namespace| namespace.name == name)
        .map(|namespace| namespace.id)
        .ok_or_else(|| LedgerError::NamespaceNameNotFound(name.to_string()))
}

pub fn create(state: &mut State, name: &str) -> Result<NamespaceId, LedgerError> {
    if state.namespaces.values().any(|namespace| namespace.name == name) {
        return Err(LedgerError::NamespaceExists(name.to_string()));
    }
    let namespace_id = state.next_namespace;
    state.next_namespace += 1;
    let mount_id = state.next_mount;
    state.next_mount += 1;
    state.mounts.insert(
        mount_id,
        Mount {
            id: mount_id,
            namespace: namespace_id,
            parent: None,
            name: String::new(),
            fs_key: format!("namespace:{name}"),
            read_only: false,
            propagation: Propagation::Private,
            state: MountState::Visible,
            refs: 0,
            generation: 1,
            origin: None,
        },
    );
    state.namespaces.insert(
        namespace_id,
        Namespace {
            id: namespace_id,
            name: name.to_string(),
            root: mount_id,
        },
    );
    Ok(namespace_id)
}

pub fn clone_namespace(
    state: &mut State,
    source: NamespaceId,
    name: &str,
    mode: CloneMode,
) -> Result<NamespaceId, LedgerError> {
    if state.namespaces.values().any(|namespace| namespace.name == name) {
        return Err(LedgerError::NamespaceExists(name.to_string()));
    }
    let source_root = state
        .namespaces
        .get(&source)
        .ok_or(LedgerError::NamespaceNotFound(source))?
        .root;
    let ids = tree::subtree_preorder(state, source_root);
    let mounts_needed = ids.len() as u64;
    preflight_capacity(state, 1, mounts_needed, 0)?;
    let new_namespace = state.next_namespace;
    state.next_namespace += 1;
    let mut mapping = BTreeMap::<MountId, MountId>::new();
    for old_id in &ids {
        let new_id = state.next_mount;
        state.next_mount += 1;
        mapping.insert(*old_id, new_id);
    }
    for old_id in ids {
        let old = state.mounts[&old_id].clone();
        let id = mapping[&old_id];
        let propagation = match mode {
            CloneMode::Shared => old.propagation,
            CloneMode::Private => Propagation::Private,
        };
        state.mounts.insert(
            id,
            Mount {
                id,
                namespace: new_namespace,
                parent: old.parent.map(|parent| mapping[&parent]),
                name: old.name,
                fs_key: old.fs_key,
                read_only: old.read_only,
                propagation,
                state: MountState::Visible,
                refs: 0,
                generation: old.generation,
                origin: Some(old.id),
            },
        );
    }
    let new_root = mapping[&source_root];
    state.namespaces.insert(
        new_namespace,
        Namespace {
            id: new_namespace,
            name: name.to_string(),
            root: new_root,
        },
    );
    Ok(new_namespace)
}

/// Clone the visible subtree rooted at `path` inside `source` into a new
/// namespace whose root is the copy of that subtree root.
pub fn clone_subtree(
    state: &mut State,
    source: NamespaceId,
    path: &str,
    name: &str,
    mode: CloneMode,
) -> Result<NamespaceId, LedgerError> {
    let anchor = tree::resolve(state, source, path)?;
    clone_subtree_at(state, source, anchor, name, mode)
}

/// Clone the visible subtree rooted at the visible mount `anchor` into a
/// brand-new namespace.
///
/// The clone is rooted at the copy of `anchor`; that copy has no parent at all,
/// so it never retains a link back into the source tree. Mounts below it are
/// copied with parent links rewritten inside the clone only. Read-only flags,
/// backing keys, and generation counters are carried over unchanged, so a
/// read-only subtree root keeps rejecting children and open references keep
/// matching their generation.
///
/// Shared peer groups are snapshotted: every group that appears inside the
/// subtree gets a fresh group identifier that is used consistently by all the
/// cloned mounts, so sharing inside the clone keeps working while peer and
/// slave propagation to the source namespace is severed. A slave mount whose
/// master group has no shared member inside the subtree becomes private, since
/// there is nothing left to follow.
///
/// The whole operation is transactional. The number of namespace, mount, and
/// peer-group identifiers is counted up front and checked before anything is
/// allocated or inserted. A failure leaves `state` unchanged and consumes no
/// identifiers.
pub fn clone_subtree_at(
    state: &mut State,
    source: NamespaceId,
    anchor: MountId,
    name: &str,
    mode: CloneMode,
) -> Result<NamespaceId, LedgerError> {
    if state.namespaces.values().any(|namespace| namespace.name == name) {
        return Err(LedgerError::NamespaceExists(name.to_string()));
    }
    let namespace = state
        .namespaces
        .get(&source)
        .ok_or(LedgerError::NamespaceNotFound(source))?;
    let anchor_mount = state
        .mounts
        .get(&anchor)
        .ok_or(LedgerError::MountNotFound(anchor))?;
    if anchor_mount.namespace != namespace.id || anchor_mount.state != MountState::Visible {
        return Err(LedgerError::PathNotFound {
            namespace: source,
            path: tree::path_of(state, anchor)?,
        });
    }

    let ids = tree::subtree_preorder(state, anchor);
    let mounts_needed = ids.len() as u64;
    let group_map = match mode {
        CloneMode::Shared => plan_peer_groups(state, &ids),
        CloneMode::Private => BTreeSet::new(),
    };
    preflight_capacity(state, 1, mounts_needed, group_map.len() as u64)?;

    // Every allocation below is now known to fit, so these increments cannot
    // overflow and no identifier is consumed when the check above fails.
    let new_namespace = state.next_namespace;
    state.next_namespace += 1;
    let mut mapping = BTreeMap::<MountId, MountId>::new();
    for old_id in &ids {
        let new_id = state.next_mount;
        state.next_mount += 1;
        mapping.insert(*old_id, new_id);
    }
    // Give the subtree's shared/slave groups fresh identifiers so nothing in
    // the clone stays attached to propagation from the source namespace.
    let mut fresh_groups = BTreeMap::<PeerGroupId, PeerGroupId>::new();
    for old_group in &group_map {
        fresh_groups.insert(*old_group, state.next_peer);
        state.next_peer += 1;
    }

    for old_id in &ids {
        let id = mapping[old_id];
        let mount = {
            let old = &state.mounts[old_id];
            let propagation = match mode {
                CloneMode::Shared => remap_propagation(old.propagation, &fresh_groups),
                CloneMode::Private => Propagation::Private,
            };
            let parent = if old.id == anchor {
                // The new root must not remember the source parent.
                None
            } else {
                old.parent.map(|parent| mapping[&parent])
            };
            Mount {
                id,
                namespace: new_namespace,
                parent,
                name: old.name.clone(),
                fs_key: old.fs_key.clone(),
                read_only: old.read_only,
                propagation,
                state: MountState::Visible,
                refs: 0,
                generation: old.generation,
                origin: Some(old.id),
            }
        };
        state.mounts.insert(id, mount);
    }
    state.namespaces.insert(
        new_namespace,
        Namespace {
            id: new_namespace,
            name: name.to_string(),
            root: mapping[&anchor],
        },
    );
    Ok(new_namespace)
}

fn plan_peer_groups(state: &State, ids: &[MountId]) -> BTreeSet<PeerGroupId> {
    let mut defined = BTreeSet::new();
    for id in ids {
        if let Propagation::Shared(group) = state.mounts[id].propagation {
            defined.insert(group);
        }
    }
    let mut groups = BTreeSet::new();
    for id in ids {
        match state.mounts[id].propagation {
            Propagation::Shared(group) => {
                groups.insert(group);
            }
            Propagation::Slave { master } => {
                if defined.contains(&master) {
                    groups.insert(master);
                }
            }
            Propagation::Private => {}
        }
    }
    groups
}

fn remap_propagation(
    propagation: Propagation,
    groups: &BTreeMap<PeerGroupId, PeerGroupId>,
) -> Propagation {
    match propagation {
        Propagation::Private => Propagation::Private,
        Propagation::Shared(group) => {
            Propagation::Shared(groups.get(&group).copied().unwrap_or(group))
        }
        Propagation::Slave { master } => match groups.get(&master).copied() {
            // A master group defined only outside the subtree would keep the
            // clone attached to the source, so the copy becomes private.
            Some(fresh) => Propagation::Slave { master: fresh },
            None => Propagation::Private,
        },
    }
}

fn preflight_capacity(
    state: &State,
    namespaces: u64,
    mounts: u64,
    peers: u64,
) -> Result<(), LedgerError> {
    let check = |next: u64, count: u64| -> Result<(), LedgerError> {
        if count == 0 {
            return Ok(());
        }
        // The last usable identifier is u64::MAX; using it would leave no room
        // for the increment, so the strictly-greater values are what count.
        let available = u64::MAX.saturating_sub(next);
        if available >= count {
            Ok(())
        } else {
            Err(LedgerError::CapacityExceeded {
                requested: count,
                available,
            })
        }
    };
    check(state.next_namespace, namespaces)?;
    check(state.next_mount, mounts)?;
    check(state.next_peer, peers)?;
    Ok(())
}
