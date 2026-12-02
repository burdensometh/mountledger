use std::collections::BTreeMap;

use crate::model::{
    LedgerError, Mount, MountId, MountState, Namespace, NamespaceId, NamespaceState, Propagation,
    State,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainOutcome {
    pub namespace: NamespaceId,
    pub detached: Vec<MountId>,
    pub refs: u64,
    pub retired: bool,
}

pub fn namespace_by_name(state: &State, name: &str) -> Result<NamespaceId, LedgerError> {
    state
        .namespaces
        .values()
        .find(|namespace| namespace.name == name)
        .map(|namespace| namespace.id)
        .ok_or_else(|| LedgerError::NamespaceNameNotFound(name.to_string()))
}

/// A draining namespace rejects every request that could establish a new
/// reference or attach a new mount: open, mount, clone and propagation changes.
pub fn ensure_active(state: &State, namespace: NamespaceId) -> Result<(), LedgerError> {
    let entry = state
        .namespaces
        .get(&namespace)
        .ok_or(LedgerError::NamespaceNotFound(namespace))?;
    match entry.state {
        NamespaceState::Active => Ok(()),
        NamespaceState::Draining => Err(LedgerError::NamespaceDraining(entry.name.clone())),
    }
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
            state: NamespaceState::Active,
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
    ensure_active(state, source)?;
    if state.namespaces.values().any(|namespace| namespace.name == name) {
        return Err(LedgerError::NamespaceExists(name.to_string()));
    }
    let source_root = state
        .namespaces
        .get(&source)
        .ok_or(LedgerError::NamespaceNotFound(source))?
        .root;
    let new_namespace = state.next_namespace;
    state.next_namespace += 1;
    let ids = tree::subtree_preorder(state, source_root);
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
            state: NamespaceState::Active,
        },
    );
    Ok(new_namespace)
}

/// Begin draining a namespace. Every visible mount is detached at once, so the
/// paths disappear from new lookup while mounts carrying open references stay
/// inspectable on their old identity. The namespace name remains reserved: a
/// same-name replacement is rejected until the last old reference closes.
pub fn drain(state: &mut State, name: &str) -> Result<DrainOutcome, LedgerError> {
    let namespace = namespace_by_name(state, name)?;
    ensure_active(state, namespace)?;
    let mount_ids: Vec<MountId> = state
        .mounts
        .values()
        .filter(|mount| mount.namespace == namespace)
        .map(|mount| mount.id)
        .collect();
    let root = state
        .namespaces
        .get(&namespace)
        .ok_or(LedgerError::NamespaceNotFound(namespace))?
        .root;
    let mut detached = Vec::new();
    let mut reclaimed = Vec::new();
    for id in &mount_ids {
        let entry = state.mounts.get_mut(id).expect("drain target exists");
        if entry.state == MountState::Visible {
            entry.state = MountState::Detached;
            detached.push(*id);
        }
        // The root never carries open references but must survive as the
        // draining placeholder until finalize removes the whole namespace.
        if entry.refs == 0 && *id != root {
            reclaimed.push(*id);
        }
    }
    for id in &reclaimed {
        state.mounts.remove(id);
    }
    state
        .namespaces
        .get_mut(&namespace)
        .expect("drain namespace exists")
        .state = NamespaceState::Draining;
    let refs = drain_ref_count(state, namespace);
    let retired = if refs == 0 {
        finalize(state, namespace);
        true
    } else {
        false
    };
    Ok(DrainOutcome {
        namespace,
        detached,
        refs,
        retired,
    })
}

/// Finalize a draining namespace once the last old reference has been released.
/// All surviving detached mounts and the namespace record are removed together,
/// freeing the name and guaranteeing the next same-name create gets a fresh
/// namespace identity and fresh mount identities.
pub fn finalize_if_drained(state: &mut State, namespace: NamespaceId) -> bool {
    let is_draining = state
        .namespaces
        .get(&namespace)
        .is_some_and(|entry| entry.state == NamespaceState::Draining);
    if is_draining && drain_ref_count(state, namespace) == 0 {
        finalize(state, namespace);
        true
    } else {
        false
    }
}

fn drain_ref_count(state: &State, namespace: NamespaceId) -> u64 {
    state
        .mounts
        .values()
        .filter(|mount| mount.namespace == namespace)
        .map(|mount| mount.refs)
        .sum()
}

fn finalize(state: &mut State, namespace: NamespaceId) {
    let ids: Vec<MountId> = state
        .mounts
        .values()
        .filter(|mount| mount.namespace == namespace)
        .map(|mount| mount.id)
        .collect();
    for id in ids {
        state.mounts.remove(&id);
    }
    state.namespaces.remove(&namespace);
}

