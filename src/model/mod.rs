use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub type NamespaceId = u64;
pub type MountId = u64;
pub type RefId = u64;
pub type PeerGroupId = u64;
pub type OperationId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Propagation {
    Private,
    Shared(PeerGroupId),
    Slave { master: PeerGroupId },
}

impl Propagation {
    pub fn encode(self) -> String {
        match self {
            Self::Private => "private".to_string(),
            Self::Shared(group) => format!("shared:{group}"),
            Self::Slave { master } => format!("slave:{master}"),
        }
    }

    pub fn decode(value: &str) -> Result<Self, LedgerError> {
        if value == "private" {
            return Ok(Self::Private);
        }
        let (kind, raw) = value
            .split_once(':')
            .ok_or_else(|| LedgerError::InvalidPropagation(value.to_string()))?;
        let id = raw
            .parse::<u64>()
            .map_err(|_| LedgerError::InvalidPropagation(value.to_string()))?;
        match kind {
            "shared" => Ok(Self::Shared(id)),
            "slave" => Ok(Self::Slave { master: id }),
            _ => Err(LedgerError::InvalidPropagation(value.to_string())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountState {
    Visible,
    Detached,
}

impl MountState {
    pub fn encode(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Detached => "detached",
        }
    }

    pub fn decode(value: &str) -> Result<Self, LedgerError> {
        match value {
            "visible" => Ok(Self::Visible),
            "detached" => Ok(Self::Detached),
            _ => Err(LedgerError::InvalidState(value.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Namespace {
    pub id: NamespaceId,
    pub name: String,
    pub root: MountId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub id: MountId,
    pub namespace: NamespaceId,
    pub parent: Option<MountId>,
    pub name: String,
    pub fs_key: String,
    pub read_only: bool,
    pub propagation: Propagation,
    pub state: MountState,
    pub refs: u64,
    pub generation: u64,
    pub origin: Option<MountId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRef {
    pub id: RefId,
    pub mount: MountId,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRecord {
    pub operation: OperationId,
    pub mounts: Vec<MountId>,
}

/// Lifecycle state of one fan-out recipient of a propagation event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryState {
    /// The recipient has not received its replica yet; the event can be replayed.
    Pending,
    /// The replica mount was created and its identity is recorded.
    Applied,
    /// The recipient will never receive the replica (e.g. the source was revoked).
    Cancelled,
}

impl DeliveryState {
    pub fn encode(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Applied => "applied",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn decode(value: &str) -> Result<Self, LedgerError> {
        match value {
            "pending" => Ok(Self::Pending),
            "applied" => Ok(Self::Applied),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(LedgerError::InvalidState(value.to_string())),
        }
    }
}

/// Whole-event rollup derived from its deliveries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventStatus {
    /// At least one recipient is still pending and the event is replayable.
    Open,
    /// Every recipient has its replica.
    Complete,
    /// No recipient is pending and at least one delivery was cancelled.
    Cancelled,
}

impl EventStatus {
    pub fn encode(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Complete => "complete",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One recipient target (a parent mount in a receiver namespace) of a propagation event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// Stable fan-out ordinal, preserved across retries and checkpoint rounds.
    pub index: usize,
    /// The parent mount under which the replica is created.
    pub target_parent: MountId,
    pub state: DeliveryState,
    /// The created replica mount once [`DeliveryState::Applied`].
    pub mount: Option<MountId>,
    /// Transient failure note while pending, or the cancellation reason.
    pub note: Option<String>,
}

/// A durable, replayable propagation event. The original `mount` request is stored
/// verbatim so a retry with the same operation ID can drive only the pending
/// recipients without rebuilding any already applied instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropagationEvent {
    pub operation: OperationId,
    pub source_namespace: NamespaceId,
    /// Parent mount the requested path was resolved under in the originating namespace.
    pub source_parent: MountId,
    /// The source-side mount instance created by this event (its origin identity).
    pub source_mount: Option<MountId>,
    pub name: String,
    pub fs_key: String,
    pub read_only: bool,
    pub propagation: Propagation,
    pub deliveries: Vec<Delivery>,
}

impl PropagationEvent {
    pub fn status(&self) -> EventStatus {
        let mut has_pending = false;
        let mut has_cancelled = false;
        for delivery in &self.deliveries {
            match delivery.state {
                DeliveryState::Pending => has_pending = true,
                DeliveryState::Cancelled => has_cancelled = true,
                DeliveryState::Applied => {}
            }
        }
        if has_pending {
            EventStatus::Open
        } else if has_cancelled {
            EventStatus::Cancelled
        } else {
            EventStatus::Complete
        }
    }

    /// Applied replica ids in stable fan-out order.
    pub fn applied_mounts(&self) -> Vec<MountId> {
        self.deliveries
            .iter()
            .filter_map(|delivery| delivery.mount)
            .collect()
    }

    /// Target parent ids still waiting for delivery, in fan-out order.
    pub fn pending_targets(&self) -> Vec<MountId> {
        self.deliveries
            .iter()
            .filter(|delivery| delivery.state == DeliveryState::Pending)
            .map(|delivery| delivery.target_parent)
            .collect()
    }

    /// Target parent ids whose delivery was cancelled, in fan-out order.
    pub fn cancelled_targets(&self) -> Vec<MountId> {
        self.deliveries
            .iter()
            .filter(|delivery| delivery.state == DeliveryState::Cancelled)
            .map(|delivery| delivery.target_parent)
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub next_namespace: NamespaceId,
    pub next_mount: MountId,
    pub next_ref: RefId,
    pub next_peer: PeerGroupId,
    pub namespaces: BTreeMap<NamespaceId, Namespace>,
    pub mounts: BTreeMap<MountId, Mount>,
    pub refs: BTreeMap<RefId, OpenRef>,
    pub operations: BTreeMap<OperationId, OperationRecord>,
    /// Durable replayable propagation events keyed by operation ID.
    pub events: BTreeMap<OperationId, PropagationEvent>,
    pub failpoints: BTreeSet<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            next_namespace: 1,
            next_mount: 1,
            next_ref: 1,
            next_peer: 1,
            namespaces: BTreeMap::new(),
            mounts: BTreeMap::new(),
            refs: BTreeMap::new(),
            operations: BTreeMap::new(),
            events: BTreeMap::new(),
            failpoints: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerError {
    NamespaceNotFound(NamespaceId),
    NamespaceNameNotFound(String),
    NamespaceExists(String),
    MountNotFound(MountId),
    PathNotFound { namespace: NamespaceId, path: String },
    PathExists { namespace: NamespaceId, path: String },
    RefNotFound(RefId),
    InvalidPath(String),
    InvalidPropagation(String),
    InvalidState(String),
    ReadOnlyParent(MountId),
    RootUnmount,
    HasChildren(MountId),
    CorruptCheckpoint(String),
    UnsupportedCheckpoint(u32),
    Failed(String),
    Command(String),
    Io(String),
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NamespaceNotFound(id) => write!(f, "namespace {id} not found"),
            Self::NamespaceNameNotFound(name) => write!(f, "namespace {name} not found"),
            Self::NamespaceExists(name) => write!(f, "namespace {name} already exists"),
            Self::MountNotFound(id) => write!(f, "mount {id} not found"),
            Self::PathNotFound { namespace, path } => {
                write!(f, "path {path} not found in namespace {namespace}")
            }
            Self::PathExists { namespace, path } => {
                write!(f, "path {path} already exists in namespace {namespace}")
            }
            Self::RefNotFound(id) => write!(f, "reference {id} not found"),
            Self::InvalidPath(path) => write!(f, "invalid path {path}"),
            Self::InvalidPropagation(value) => write!(f, "invalid propagation {value}"),
            Self::InvalidState(value) => write!(f, "invalid state {value}"),
            Self::ReadOnlyParent(id) => write!(f, "mount {id} is read-only"),
            Self::RootUnmount => write!(f, "namespace root cannot be unmounted"),
            Self::HasChildren(id) => write!(f, "mount {id} has visible children"),
            Self::CorruptCheckpoint(message) => write!(f, "corrupt checkpoint: {message}"),
            Self::UnsupportedCheckpoint(version) => {
                write!(f, "unsupported checkpoint version {version}")
            }
            Self::Failed(name) => write!(f, "failpoint {name} fired"),
            Self::Command(message) => write!(f, "command error: {message}"),
            Self::Io(message) => write!(f, "io error: {message}"),
        }
    }
}

impl std::error::Error for LedgerError {}

impl From<std::io::Error> for LedgerError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

