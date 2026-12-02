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
    pub failpoints: BTreeSet<String>,
    /// Derived index: peer group id -> visible mounts that are `Shared(group)`.
    /// Rebuilt after recovery and maintained incrementally on every role change.
    pub peer_members: BTreeMap<PeerGroupId, BTreeSet<MountId>>,
    /// Derived index: master group id -> visible mounts that are `Slave { master }`.
    pub slave_members: BTreeMap<PeerGroupId, BTreeSet<MountId>>,
    /// Derived index: visible parent mount -> child name -> child mount.
    pub child_by_name: BTreeMap<MountId, BTreeMap<String, MountId>>,
    /// Runtime-only instrumentation (not part of checkpoints): number of mounts
    /// inspected by the propagation subsystem while resolving receiver sets.
    pub propagation_inspections: u64,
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
            failpoints: BTreeSet::new(),
            peer_members: BTreeMap::new(),
            slave_members: BTreeMap::new(),
            child_by_name: BTreeMap::new(),
            propagation_inspections: 0,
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

