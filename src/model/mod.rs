use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub type NamespaceId = u64;
pub type MountId = u64;
pub type RefId = u64;
pub type PeerGroupId = u64;
pub type OperationId = String;
/// Client-supplied idempotency key for a reference ownership transfer
/// ("转移号"). Retrying a transfer with the same id replays the original
/// outcome instead of moving the reference again.
pub type TransferId = String;
/// Identifier of a local client that holds a transferred reference.
pub type ClientId = String;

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

/// Durable record of one reference handoff from one local client to another.
///
/// The transfer atomically replaces [`OpenRef`] `old_ref` with `new_ref`
/// pointing at the same mount instance and carrying the same mount
/// `generation`. The record is the idempotency ledger: a retry carrying the
/// same [`TransferId`] returns the stored `new_ref` without touching reference
/// counts, and the record survives checkpoint/reopen so that both receipts
/// already delivered and receipts still pending (lost in transit) converge on
/// the same ownership result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRecord {
    pub id: TransferId,
    /// The local client receiving ownership of the reference.
    pub client: ClientId,
    /// Reference number that was invalidated by the transfer.
    pub old_ref: RefId,
    /// New reference number owned by `client`; readable until closed.
    pub new_ref: RefId,
    /// The mount instance the handed-over reference still addresses.
    pub mount: MountId,
    /// Original mount generation preserved across the handoff.
    pub generation: u64,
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
    /// Idempotency ledger for reference transfers, keyed by transfer number.
    pub transfers: BTreeMap<TransferId, TransferRecord>,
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
            transfers: BTreeMap::new(),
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
    TransferConflict(String),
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
            Self::TransferConflict(message) => write!(f, "transfer conflict: {message}"),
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

