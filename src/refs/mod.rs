use crate::model::{
    LedgerError, MountId, MountState, OpenRef, RefId, State, TransferRecord,
};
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

pub fn close(state: &mut State, reference: RefId) -> Result<bool, LedgerError> {
    let handle = state.refs.remove(&reference).ok_or(LedgerError::RefNotFound(reference))?;
    let mount = state
        .mounts
        .get_mut(&handle.mount)
        .ok_or(LedgerError::MountNotFound(handle.mount))?;
    if mount.refs == 0 {
        return Err(LedgerError::CorruptCheckpoint(format!(
            "reference count underflow on mount {}",
            mount.id
        )));
    }
    mount.refs -= 1;
    let reclaim = mount.refs == 0 && mount.state == MountState::Detached;
    let mount_id = mount.id;
    if reclaim {
        state.mounts.remove(&mount_id);
    }
    Ok(reclaim)
}

pub fn unmount(state: &mut State, namespace: u64, path: &str, propagate: bool) -> Result<Vec<MountId>, LedgerError> {
    let mount = tree::resolve(state, namespace, path)?;
    if state.mounts[&mount].parent.is_none() {
        return Err(LedgerError::RootUnmount);
    }
    let targets = if propagate {
        propagation::corresponding_mounts(state, mount)?
    } else {
        vec![mount]
    };
    for target in &targets {
        if !tree::visible_children(state, *target).is_empty() {
            return Err(LedgerError::HasChildren(*target));
        }
    }
    let mut detached = Vec::new();
    let mut reclaimed = Vec::new();
    for target in targets {
        let entry = state.mounts.get_mut(&target).ok_or(LedgerError::MountNotFound(target))?;
        entry.state = MountState::Detached;
        detached.push(target);
        if entry.refs == 0 {
            reclaimed.push(target);
        }
    }
    for target in reclaimed {
        state.mounts.remove(&target);
    }
    Ok(detached)
}

/// Hand an open reference over to another local client.
///
/// The transfer number `transfer_id` is the idempotency key for the handoff:
///
/// * The first call replaces [`OpenRef`] `old_ref` with a freshly allocated
///   `new_ref` that addresses the same mount and records the same mount
///   generation. The old reference row is removed, so the old reference
///   number is immediately invalid; the mount's reference count is unchanged
///   because one reference row is replaced by another.
/// * A retry with the same `transfer_id` (for example after a lost receipt)
///   returns the original [`TransferRecord`] — including the original
///   `new_ref` — without allocating a reference, moving rows, or touching the
///   reference count.
///
/// The record is kept in [`State::transfers`] and is checkpointed, so a reopen
/// preserves the ownership outcome for both transfers whose receipt was
/// delivered and transfers whose confirmation is still pending.
pub fn transfer(
    state: &mut State,
    old_ref: RefId,
    client: &str,
    transfer_id: &str,
) -> Result<TransferRecord, LedgerError> {
    // Idempotent replay before any validation of the old number: after a
    // successful handoff the old reference is already invalid, and a retried
    // receipt recovery must still converge on the stored new reference.
    if let Some(record) = state.transfers.get(transfer_id) {
        if record.old_ref != old_ref || record.client != client {
            return Err(LedgerError::TransferConflict(format!(
                "transfer {transfer_id} already moved ref {} to client {} as ref {}; \
                 request tries ref {old_ref} for client {client}",
                record.old_ref, record.client, record.new_ref
            )));
        }
        return Ok(record.clone());
    }

    let handle = state
        .refs
        .get(&old_ref)
        .ok_or(LedgerError::RefNotFound(old_ref))?
        .clone();
    let mount = state
        .mounts
        .get(&handle.mount)
        .ok_or(LedgerError::MountNotFound(handle.mount))?;
    if mount.generation != handle.generation {
        return Err(LedgerError::CorruptCheckpoint(format!(
            "reference {old_ref} generation mismatch"
        )));
    }
    // Preserve the original mount generation on the replacement reference.
    let mount_id = handle.mount;
    let generation = handle.generation;

    let new_ref = state.next_ref;
    state.next_ref += 1;

    // Ownership move: invalidate the old number and publish the new one. The
    // mount.refs counter stays exactly the same (row-for-row replacement);
    // validation cross-checks the row count against the counter.
    state.refs.remove(&old_ref);
    state.refs.insert(
        new_ref,
        OpenRef {
            id: new_ref,
            mount: mount_id,
            generation,
        },
    );

    let record = TransferRecord {
        id: transfer_id.to_string(),
        client: client.to_string(),
        old_ref,
        new_ref,
        mount: mount_id,
        generation,
    };
    state
        .transfers
        .insert(transfer_id.to_string(), record.clone());
    Ok(record)
}

