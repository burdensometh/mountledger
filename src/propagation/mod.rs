use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::model::{
    Delivery, DeliveryState, LedgerError, Mount, MountId, MountState, OperationId, OperationRecord,
    PeerGroupId, Propagation, PropagationEvent, State,
};
use crate::tree;

/// Failpoint that simulates a transient failure of the second fan-out recipient.
pub const FAILPOINT_AFTER_FIRST: &str = "propagation.after_first";

/// Note recorded on deliveries that are cancelled because their source mount was revoked.
pub const CANCEL_REASON_SOURCE_REVOKED: &str = "source-revoked";

/// Note recorded on deliveries whose recipient parent mount was revoked before delivery.
pub const CANCEL_REASON_TARGET_PARENT_REVOKED: &str = "target-parent-revoked";

/// Explicit outcome of a `mount` call (or an operation-ID retry).
///
/// `applied` is the cumulative list of mount identities owned by the operation in
/// stable fan-out order. `pending` and `cancelled` name the recipient *parent mounts*
/// that still need delivery or were terminalised by a source revocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountReport {
    pub operation: OperationId,
    pub applied: Vec<MountId>,
    pub pending: Vec<MountId>,
    pub cancelled: Vec<MountId>,
    /// Mount ids created by this particular call (empty on a pure idempotent retry).
    pub created: Vec<MountId>,
    /// True when this call drove an already recorded event.
    pub resumed: bool,
    /// True for a legacy operation record restored from an older checkpoint.
    pub legacy: bool,
}

impl MountReport {
    fn from_event(event: &PropagationEvent, created: Vec<MountId>, resumed: bool) -> Self {
        Self {
            operation: event.operation.clone(),
            applied: event.applied_mounts(),
            pending: event.pending_targets(),
            cancelled: event.cancelled_targets(),
            created,
            resumed,
            legacy: false,
        }
    }

    fn legacy(operation: OperationId, mounts: Vec<MountId>) -> Self {
        Self {
            operation,
            applied: mounts,
            pending: Vec::new(),
            cancelled: Vec::new(),
            created: Vec::new(),
            resumed: true,
            legacy: true,
        }
    }
}

/// A cancellation record produced when a revocation terminalises pending deliveries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancellationNote {
    pub operation: OperationId,
    pub targets: Vec<MountId>,
    pub reason: String,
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

/// All recipient parent mounts for a child created under `source_parent`, including
/// the source parent itself. The set is deduplicated and ordered by mount id so that
/// fan-out order is deterministic across calls and retries.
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

/// Create (or resume) a propagated mount operation.
///
/// A new operation fans out to every receiver. Recipients that fail transiently are
/// left as [`DeliveryState::Pending`] inside a durable [`PropagationEvent`]; the
/// mounts already applied are never rolled back. Repeating the same operation ID
/// resumes the recorded event and drives only its pending deliveries, so successful
/// instances keep their identities.
pub fn mount(
    state: &mut State,
    namespace: u64,
    path: &str,
    fs_key: &str,
    read_only: bool,
    propagation: Propagation,
    operation: &str,
) -> Result<MountReport, LedgerError> {
    // Same operation ID with a recorded replayable event: resume, never rebuild.
    if state.events.contains_key(operation) {
        return replay_operation(state, operation);
    }
    // Operation recorded by an older checkpoint format without an event log: the
    // historical idempotency contract returns the original mount identities.
    if let Some(record) = state.operations.get(operation).cloned() {
        return Ok(MountReport::legacy(operation.to_string(), record.mounts));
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

    let targets = receivers(state, source_parent)?;
    // Drive the issuing source parent first (it is the event's origin instance and
    // anchors source-revocation cancellation); the remaining recipients keep the
    // deterministic ascending-id order from `receivers`.
    let mut ordered_targets = Vec::with_capacity(targets.len());
    ordered_targets.push(source_parent);
    ordered_targets.extend(targets.into_iter().filter(|id| *id != source_parent));
    let mut event = PropagationEvent {
        operation: operation.to_string(),
        source_namespace: namespace,
        source_parent,
        source_mount: None,
        name,
        fs_key: fs_key.to_string(),
        read_only,
        propagation,
        deliveries: ordered_targets
            .into_iter()
            .enumerate()
            .map(|(index, target_parent)| Delivery {
                index,
                target_parent,
                state: DeliveryState::Pending,
                mount: None,
                note: None,
            })
            .collect(),
    };

    let created = drive_deliveries(state, &mut event)?;
    finalize_event(state, event, created, false)
}

/// Re-drive every pending delivery of the event recorded under `operation`.
/// Applied and cancelled deliveries are untouched.
pub fn replay_operation(state: &mut State, operation: &str) -> Result<MountReport, LedgerError> {
    let event = state
        .events
        .get(operation)
        .ok_or_else(|| LedgerError::Command(format!("no replayable event for operation {operation}")))?
        .clone();
    let mut event = event;
    let created = drive_deliveries(state, &mut event)?;
    finalize_event(state, event, created, true)
}

fn finalize_event(
    state: &mut State,
    event: PropagationEvent,
    created: Vec<MountId>,
    resumed: bool,
) -> Result<MountReport, LedgerError> {
    let applied = event.applied_mounts();
    // Keep the compact operation index (and its checkpoint `O` record) aligned
    // with the cumulative applied identities.
    state.operations.insert(
        event.operation.clone(),
        OperationRecord {
            operation: event.operation.clone(),
            mounts: applied.clone(),
        },
    );
    let report = MountReport::from_event(&event, created, resumed);
    state.events.insert(event.operation.clone(), event);
    Ok(report)
}

/// Drive all currently pending deliveries of `event` in stable fan-out order.
///
/// A recipient-level failure (the injected failpoint or a name conflict at the
/// target) is recorded on the delivery and stops the batch; the failed recipient and
/// every unprocessed recipient remain pending for a later retry. Already created
/// mounts are committed immediately.
fn drive_deliveries(
    state: &mut State,
    event: &mut PropagationEvent,
) -> Result<Vec<MountId>, LedgerError> {
    let mut created = Vec::new();
    for delivery in event.deliveries.iter_mut() {
        if delivery.state != DeliveryState::Pending {
            continue;
        }
        if state.failpoints.contains(FAILPOINT_AFTER_FIRST) && delivery.index == 1 {
            delivery.note = Some(format!("failpoint:{FAILPOINT_AFTER_FIRST}"));
            break;
        }

        let target_parent = delivery.target_parent;
        let Some(parent_mount) = state.mounts.get(&target_parent).cloned() else {
            // The recipient parent was revoked/reclaimed before delivery could run;
            // the replica can never be created, so record a cancellation instead of
            // stranding the event as permanently pending.
            delivery.state = DeliveryState::Cancelled;
            delivery.note = Some(CANCEL_REASON_TARGET_PARENT_REVOKED.to_string());
            continue;
        };
        if state.mounts.values().any(|mount| {
            mount.parent == Some(target_parent)
                && mount.name == event.name
                && mount.state == MountState::Visible
        }) {
            let path = format!(
                "{}/{}",
                tree::path_of(state, target_parent)?.trim_end_matches('/'),
                event.name
            );
            delivery.note = Some(format!("path-exists:{path}"));
            break;
        }

        let id = state.next_mount;
        state.next_mount += 1;
        let target_read_only = event.read_only || parent_mount.read_only;
        let origin = if target_parent == event.source_parent {
            None
        } else {
            event.source_mount.or_else(|| created.first().copied())
        };
        state.mounts.insert(
            id,
            Mount {
                id,
                namespace: parent_mount.namespace,
                parent: Some(target_parent),
                name: event.name.clone(),
                fs_key: event.fs_key.clone(),
                read_only: target_read_only,
                propagation: event.propagation,
                state: MountState::Visible,
                refs: 0,
                generation: 1,
                origin,
            },
        );
        if target_parent == event.source_parent {
            event.source_mount = Some(id);
        }
        delivery.state = DeliveryState::Applied;
        delivery.mount = Some(id);
        delivery.note = None;
        created.push(id);
    }

    // Every propagated replica traces back to the originating source instance,
    // regardless of the (id-ordered) processing order of the receivers.
    if let Some(source_id) = event.source_mount {
        for delivery in &event.deliveries {
            if delivery.target_parent == event.source_parent {
                continue;
            }
            if let Some(mount_id) = delivery.mount {
                if let Some(mount) = state.mounts.get_mut(&mount_id) {
                    mount.origin = Some(source_id);
                }
            }
        }
    }
    Ok(created)
}

/// Terminalise pending deliveries affected by a set of revoked (unmounted) mounts.
///
/// Two revocation shapes are handled:
/// - the event's originating source mount was revoked: *all* still-pending deliveries
///   become `source-revoked` cancellations;
/// - a delivery's own recipient parent mount was revoked (possible with nested shared
///   parents): that delivery becomes a `target-parent-revoked` cancellation.
///
/// Returns one note per event that received cancellation records.
pub fn cancel_revoked_deliveries(
    state: &mut State,
    revoked_mounts: &[MountId],
) -> Vec<CancellationNote> {
    let mut notes = Vec::new();
    for event in state.events.values_mut() {
        let source_revoked = event
            .source_mount
            .map(|id| revoked_mounts.contains(&id))
            .unwrap_or(false);
        let mut targets = Vec::new();
        let mut reason = CANCEL_REASON_TARGET_PARENT_REVOKED;
        for delivery in event.deliveries.iter_mut() {
            if delivery.state != DeliveryState::Pending {
                continue;
            }
            if source_revoked {
                delivery.state = DeliveryState::Cancelled;
                delivery.note = Some(CANCEL_REASON_SOURCE_REVOKED.to_string());
                targets.push(delivery.target_parent);
                reason = CANCEL_REASON_SOURCE_REVOKED;
            } else if revoked_mounts.contains(&delivery.target_parent) {
                delivery.state = DeliveryState::Cancelled;
                delivery.note = Some(CANCEL_REASON_TARGET_PARENT_REVOKED.to_string());
                targets.push(delivery.target_parent);
            }
        }
        if !targets.is_empty() {
            if let Some(record) = state.operations.get_mut(&event.operation) {
                record.mounts = event.applied_mounts();
            }
            notes.push(CancellationNote {
                operation: event.operation.clone(),
                targets,
                reason: reason.to_string(),
            });
        }
    }
    notes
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

fn csv_ids(ids: &[MountId]) -> String {
    if ids.is_empty() {
        "-".to_string()
    } else {
        ids.iter().map(MountId::to_string).collect::<Vec<_>>().join(",")
    }
}

fn render_event(event: &PropagationEvent) -> Vec<String> {
    let mut lines = vec![format!(
        "event operation={} status={} source_namespace={} source_parent={} source_mount={} name={} fs={} read_only={} propagation={} applied={} pending={} cancelled={}",
        event.operation,
        event.status().encode(),
        event.source_namespace,
        event.source_parent,
        event.source_mount.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string()),
        event.name,
        event.fs_key,
        u8::from(event.read_only),
        event.propagation.encode(),
        csv_ids(&event.applied_mounts()),
        csv_ids(&event.pending_targets()),
        csv_ids(&event.cancelled_targets()),
    )];
    for delivery in &event.deliveries {
        lines.push(format!(
            "delivery operation={} index={} target={} state={} mount={} note={}",
            event.operation,
            delivery.index,
            delivery.target_parent,
            delivery.state.encode(),
            delivery.mount.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string()),
            delivery.note.as_deref().unwrap_or("-"),
        ));
    }
    lines
}

/// Render the replayable event log, optionally restricted to one operation ID.
pub fn list_events(state: &State, operation: Option<&str>) -> Vec<String> {
    let mut lines = Vec::new();
    for event in state.events.values() {
        if let Some(operation) = operation {
            if event.operation != operation {
                continue;
            }
        }
        lines.extend(render_event(event));
    }
    lines
}

/// Render events that originate in, or deliver into, the given namespace.
pub fn list_events_for_namespace(state: &State, namespace: crate::model::NamespaceId) -> Vec<String> {
    let mut lines = Vec::new();
    for event in state.events.values() {
        let touches = event.source_namespace == namespace
            || event.deliveries.iter().any(|delivery| {
                state
                    .mounts
                    .get(&delivery.target_parent)
                    .map(|parent| parent.namespace == namespace)
                    .unwrap_or(false)
            });
        if touches {
            lines.extend(render_event(event));
        }
    }
    lines
}

/// Render the outstanding replay queue.
pub fn list_pending(state: &State) -> Vec<String> {
    let mut lines = Vec::new();
    for event in state.events.values() {
        for delivery in &event.deliveries {
            if delivery.state == DeliveryState::Pending {
                lines.push(format!(
                    "pending operation={} index={} target={} note={}",
                    event.operation,
                    delivery.index,
                    delivery.target_parent,
                    delivery.note.as_deref().unwrap_or("-"),
                ));
            }
        }
    }
    lines
}

/// Render the cancellation records terminalising unfinished event deliveries.
pub fn list_cancellations(state: &State) -> Vec<String> {
    let mut lines = Vec::new();
    for event in state.events.values() {
        for delivery in &event.deliveries {
            if delivery.state == DeliveryState::Cancelled {
                lines.push(format!(
                    "cancellation operation={} target={} reason={}",
                    event.operation,
                    delivery.target_parent,
                    delivery.note.as_deref().unwrap_or(CANCEL_REASON_SOURCE_REVOKED),
                ));
            }
        }
    }
    lines
}
