use crate::model::{LedgerError, MountId, NamespaceId, State};
use crate::tree;

/// Temporarily force every mount in the subtree at `path` to be read-only.
///
/// Only the temporary `frozen` overlay is touched; intrinsic read-only bits
/// are preserved so `thaw` restores each mount to its previous state. The
/// subtree walk follows a single namespace's tree, so peer copies in other
/// namespaces keep their own state.
pub fn freeze(
    state: &mut State,
    namespace: NamespaceId,
    path: &str,
) -> Result<Vec<MountId>, LedgerError> {
    let root = tree::resolve(state, namespace, path)?;
    let affected = tree::subtree_preorder(state, root);
    for id in &affected {
        state
            .mounts
            .get_mut(id)
            .expect("subtree mount exists")
            .frozen = true;
    }
    Ok(affected)
}

/// Release a temporary read-only restriction. Mounts that were intrinsically
/// read-only before the freeze keep that bit; only the overlay is removed.
pub fn thaw(
    state: &mut State,
    namespace: NamespaceId,
    path: &str,
) -> Result<Vec<MountId>, LedgerError> {
    let root = tree::resolve(state, namespace, path)?;
    let affected = tree::subtree_preorder(state, root);
    for id in &affected {
        state
            .mounts
            .get_mut(id)
            .expect("subtree mount exists")
            .frozen = false;
    }
    Ok(affected)
}
