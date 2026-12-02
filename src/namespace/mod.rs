use std::collections::BTreeMap;

use crate::model::{LedgerError, Mount, MountId, MountState, Namespace, NamespaceId, Propagation, State};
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
        },
    );
    Ok(new_namespace)
}

/// Removes a namespace and every mount owned by it. Refuses while open
/// references still point at its mounts. Committed operation records are kept
/// and stay bound to this namespace id, so a later same-name recreation (which
/// gets a fresh id) can never inherit or replay them.
pub fn delete(state: &mut State, name: &str) -> Result<NamespaceId, LedgerError> {
    let namespace_id = namespace_by_name(state, name)?;
    let busy = state
        .refs
        .values()
        .any(|reference| state.mounts.get(&reference.mount).is_some_and(|mount| mount.namespace == namespace_id));
    if busy {
        return Err(LedgerError::NamespaceBusy(namespace_id));
    }
    state.mounts.retain(|_, mount| mount.namespace != namespace_id);
    state.namespaces.remove(&namespace_id);
    Ok(namespace_id)
}

