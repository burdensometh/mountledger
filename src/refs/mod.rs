use std::collections::BTreeSet;

use crate::model::{LedgerError, MountId, MountState, OpenRef, RefId, State};
use crate::{propagation, tree};

pub fn open(state: &mut State, namespace: u64, path: &str) -> Result<RefId, LedgerError> {
    let mount_id = tree::resolve(state, namespace, path)?;
    let generation = state.mounts[&mount_id].generation;
    let id = state.next_ref;
    state.next_ref += 1;
    state.refs.insert(
        id,
        OpenRef {
            id,
            mount: mount_id,
            generation,
        },
    );
    state.mounts.get_mut(&mount_id).expect("mount resolved").refs += 1;
    Ok(id)
}

pub fn inspect(state: &State, reference: RefId) -> Result<String, LedgerError> {
    let handle = state.refs.get(&reference).ok_or(LedgerError::RefNotFound(reference))?;
    let mount = state.mounts.get(&handle.mount).ok_or(LedgerError::MountNotFound(handle.mount))?;
    if handle.generation != mount.generation {
        return Err(LedgerError::CorruptCheckpoint(format!(
            "reference {reference} generation mismatch"
        )));
    }
    Ok(format!(
        "ref={} mount={} generation={} fs={} state={} refs={}",
        reference,
        mount.id,
        mount.generation,
        mount.fs_key,
        mount.state.encode(),
        mount.refs
    ))
}

/// A detached instance may be reclaimed only when it has no open references
/// and no remaining child instances. The second condition is what keeps a
/// parent alive until every descendant has been released.
fn is_reclaimable(state: &State, mount_id: MountId) -> bool {
    let Some(mount) = state.mounts.get(&mount_id) else {
        return false;
    };
    mount.state == MountState::Detached
        && mount.refs == 0
        && !state
            .mounts
            .values()
            .any(|child| child.parent == Some(mount_id))
}

/// Reclaim `start` if eligible, then walk up the parent chain reclaiming each
/// ancestor that became eligible. Returns the reclaimed ids in removal order
/// (deepest first).
pub fn reclaim_cascade(state: &mut State, start: MountId) -> Vec<MountId> {
    let mut reclaimed = Vec::new();
    let mut current = Some(start);
    while let Some(mount_id) = current {
        if !is_reclaimable(state, mount_id) {
            break;
        }
        let parent = state.mounts[&mount_id].parent;
        state.mounts.remove(&mount_id);
        reclaimed.push(mount_id);
        current = parent;
    }
    reclaimed
}

pub fn close(state: &mut State, reference: RefId) -> Result<bool, LedgerError> {
    let handle = state
        .refs
        .remove(&reference)
        .ok_or(LedgerError::RefNotFound(reference))?;
    let mount_id = handle.mount;
    {
        let mount = state
            .mounts
            .get_mut(&mount_id)
            .ok_or(LedgerError::MountNotFound(mount_id))?;
        if mount.refs == 0 {
            return Err(LedgerError::CorruptCheckpoint(format!(
                "reference count underflow on mount {mount_id}"
            )));
        }
        mount.refs -= 1;
    }
    // Closing the last reference of a detached leaf releases it; the cascade
    // then reclaims ancestors bottom-up once their own references and all
    // descendants are gone.
    let reclaimed = reclaim_cascade(state, mount_id);
    Ok(reclaimed.first() == Some(&mount_id))
}

/// Recursive lazy unmount.
///
/// The resolved path and, for `propagate`, every peer counterpart form the
/// detachment boundaries. Each boundary is expanded to its full recursive
/// subtree and the whole set is flipped to [`MountState::Detached`] in one
/// step, so subsequent path lookups and views cannot see any part of the
/// subtree while existing [`OpenRef`]s keep reading their original instances.
///
/// Instances without open references are reclaimed bottom-up immediately;
/// referenced instances survive and are reclaimed by [`close`] via
/// [`reclaim_cascade`], which guarantees a parent is never removed before
/// all of its descendants and its own references are released.
pub fn unmount(
    state: &mut State,
    namespace: u64,
    path: &str,
    propagate: bool,
) -> Result<Vec<MountId>, LedgerError> {
    let root = tree::resolve(state, namespace, path)?;
    if state.mounts[&root].parent.is_none() {
        return Err(LedgerError::RootUnmount);
    }
    let boundaries = if propagate {
        propagation::corresponding_mounts(state, root)?
    } else {
        vec![root]
    };

    // Expand every boundary to the closure of its parent edges. Every peer
    // therefore detaches the subtree at the same relative boundary (the
    // counterpart of the requested path plus all descendants beneath it).
    let mut targets = BTreeSet::new();
    for boundary in &boundaries {
        for mount_id in tree::subtree_ids(state, *boundary) {
            targets.insert(mount_id);
        }
    }

    // Atomic separation: no lookup can observe a partially detached subtree.
    let mut detached = Vec::with_capacity(targets.len());
    for mount_id in &targets {
        let mount = state
            .mounts
            .get_mut(mount_id)
            .ok_or(LedgerError::MountNotFound(*mount_id))?;
        mount.state = MountState::Detached;
        detached.push(*mount_id);
    }

    // Bottom-up reclamation of unreferenced instances. Processing post-order
    // ensures descendants are gone (or kept alive by references) before a
    // parent is considered; reclaim_cascade repeats the ordering up the chain.
    for boundary in &boundaries {
        for mount_id in tree::subtree_postorder(state, *boundary) {
            reclaim_cascade(state, mount_id);
        }
    }

    Ok(detached)
}
