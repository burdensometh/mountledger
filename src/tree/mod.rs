use std::collections::{BTreeMap, BTreeSet};

use crate::model::{LedgerError, Mount, MountId, MountState, NamespaceId, State};

pub fn normalize(path: &str) -> Result<String, LedgerError> {
    if !path.starts_with('/') {
        return Err(LedgerError::InvalidPath(path.to_string()));
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(LedgerError::InvalidPath(path.to_string())),
            value if value.contains('\0') || value.contains('\t') || value.contains('\n') => {
                return Err(LedgerError::InvalidPath(path.to_string()))
            }
            value => parts.push(value),
        }
    }
    Ok(if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    })
}

pub fn split_parent(path: &str) -> Result<(String, String), LedgerError> {
    let path = normalize(path)?;
    if path == "/" {
        return Err(LedgerError::InvalidPath(path));
    }
    let index = path.rfind('/').expect("normalized path contains slash");
    let parent = if index == 0 { "/" } else { &path[..index] };
    Ok((parent.to_string(), path[index + 1..].to_string()))
}

pub fn path_of(state: &State, mount_id: MountId) -> Result<String, LedgerError> {
    let mut current = state
        .mounts
        .get(&mount_id)
        .ok_or(LedgerError::MountNotFound(mount_id))?;
    let namespace = current.namespace;
    let mut names = Vec::new();
    let mut seen = BTreeSet::new();
    while let Some(parent_id) = current.parent {
        if !seen.insert(current.id) {
            return Err(LedgerError::CorruptCheckpoint(format!(
                "mount parent cycle at {}",
                current.id
            )));
        }
        names.push(current.name.clone());
        current = state
            .mounts
            .get(&parent_id)
            .ok_or(LedgerError::MountNotFound(parent_id))?;
        if current.namespace != namespace {
            return Err(LedgerError::CorruptCheckpoint(format!(
                "mount {} crosses namespace boundary",
                mount_id
            )));
        }
    }
    names.reverse();
    Ok(if names.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", names.join("/"))
    })
}

pub fn resolve(state: &State, namespace: NamespaceId, path: &str) -> Result<MountId, LedgerError> {
    let path = normalize(path)?;
    let ns = state
        .namespaces
        .get(&namespace)
        .ok_or(LedgerError::NamespaceNotFound(namespace))?;
    if path == "/" {
        return Ok(ns.root);
    }
    let mut current = ns.root;
    for name in path.trim_start_matches('/').split('/') {
        current = state
            .mounts
            .values()
            .filter(|mount| {
                mount.namespace == namespace
                    && mount.parent == Some(current)
                    && mount.name == name
                    && mount.state == MountState::Visible
            })
            .map(|mount| mount.id)
            .max()
            .ok_or_else(|| LedgerError::PathNotFound {
                namespace,
                path: path.clone(),
            })?;
    }
    Ok(current)
}

pub fn visible_children(state: &State, parent: MountId) -> Vec<MountId> {
    let mut children: Vec<_> = state
        .mounts
        .values()
        .filter(|mount| mount.parent == Some(parent) && mount.state == MountState::Visible)
        .map(|mount| mount.id)
        .collect();
    children.sort_by(|left, right| {
        let left_mount = &state.mounts[left];
        let right_mount = &state.mounts[right];
        left_mount
            .name
            .cmp(&right_mount.name)
            .then(left.cmp(right))
    });
    children
}

/// Direct child mount ids of `parent`, regardless of mount state, sorted by
/// id. Detached subtrees stay linked through parent edges so recursive
/// unmount and ordered reclamation can walk the full hierarchy.
pub fn child_ids(state: &State, parent: MountId) -> Vec<MountId> {
    let mut children: Vec<MountId> = state
        .mounts
        .values()
        .filter(|mount| mount.parent == Some(parent))
        .map(|mount| mount.id)
        .collect();
    children.sort_unstable();
    children
}

pub fn subtree_preorder(state: &State, root: MountId) -> Vec<MountId> {
    fn walk(state: &State, id: MountId, output: &mut Vec<MountId>) {
        output.push(id);
        for child in visible_children(state, id) {
            walk(state, child, output);
        }
    }
    let mut output = Vec::new();
    walk(state, root, &mut output);
    output
}

/// Every mount id in the parent-edge subtree rooted at `root` (root first,
/// descendants afterwards). Unlike [`subtree_preorder`] this follows children
/// in every state, so an already-detached descendant is part of the same
/// recursive detachment/reclamation boundary. The traversal is depth-first and
/// parent-before-child.
pub fn subtree_ids(state: &State, root: MountId) -> Vec<MountId> {
    let mut output = Vec::new();
    let mut seen = BTreeSet::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !seen.insert(id) || !state.mounts.contains_key(&id) {
            continue;
        }
        output.push(id);
        let children = child_ids(state, id);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    output
}

/// Reverse of [`subtree_ids`]: every descendant is ordered before its ancestor,
/// suitable for bottom-up reclamation.
pub fn subtree_postorder(state: &State, root: MountId) -> Vec<MountId> {
    subtree_ids(state, root).into_iter().rev().collect()
}

pub fn namespace_view(state: &State, namespace: NamespaceId) -> Result<Vec<(String, Mount)>, LedgerError> {
    let root = state
        .namespaces
        .get(&namespace)
        .ok_or(LedgerError::NamespaceNotFound(namespace))?
        .root;
    let mut view = Vec::new();
    for id in subtree_preorder(state, root) {
        let mount = state.mounts[&id].clone();
        view.push((path_of(state, id)?, mount));
    }
    view.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.id.cmp(&right.1.id)));
    Ok(view)
}

pub fn path_index(state: &State) -> Result<BTreeMap<(NamespaceId, String), MountId>, LedgerError> {
    let mut index = BTreeMap::new();
    for mount in state.mounts.values().filter(|mount| mount.state == MountState::Visible) {
        let path = path_of(state, mount.id)?;
        if index.insert((mount.namespace, path.clone()), mount.id).is_some() {
            return Err(LedgerError::CorruptCheckpoint(format!(
                "duplicate visible path {path} in namespace {}",
                mount.namespace
            )));
        }
    }
    Ok(index)
}

