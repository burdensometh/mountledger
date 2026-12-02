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
        propagation::unindex_mount(state, mount_id);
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
    // Detached mounts never become visible again, so every detached target
    // leaves the propagation and child-name indexes immediately.
    for target in &detached {
        propagation::unindex_mount(state, *target);
    }
    for target in reclaimed {
        state.mounts.remove(&target);
    }
    Ok(detached)
}

