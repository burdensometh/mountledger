use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::model::{
    Delivery, DeliveryState, LedgerError, Mount, MountState, Namespace, OpenRef, OperationRecord,
    Propagation, PropagationEvent, State,
};
use crate::tree;

const VERSION: u32 = 3;

fn escape(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        match byte {
            b'%' => output.push_str("%25"),
            b'\t' => output.push_str("%09"),
            b'\n' => output.push_str("%0A"),
            b'\r' => output.push_str("%0D"),
            byte if byte < 0x20 || byte >= 0x7f => output.push_str(&format!("%{byte:02X}")),
            byte => output.push(byte as char),
        }
    }
    output
}

fn unescape(value: &str) -> Result<String, LedgerError> {
    let bytes = value.as_bytes();
    let mut output = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            output.push(bytes[index]);
            index += 1;
            continue;
        }
        if index + 2 >= bytes.len() {
            return Err(LedgerError::CorruptCheckpoint("truncated escape".to_string()));
        }
        let raw = std::str::from_utf8(&bytes[index + 1..index + 3])
            .map_err(|_| LedgerError::CorruptCheckpoint("invalid escape".to_string()))?;
        let decoded = u8::from_str_radix(raw, 16)
            .map_err(|_| LedgerError::CorruptCheckpoint(format!("invalid escape %{raw}")))?;
        output.push(decoded);
        index += 3;
    }
    String::from_utf8(output)
        .map_err(|_| LedgerError::CorruptCheckpoint("non-utf8 string".to_string()))
}

pub fn encode(state: &State) -> String {
    let mut lines = vec![format!(
        "MOUNTLEDGER\t{}\t{}\t{}\t{}\t{}",
        VERSION, state.next_namespace, state.next_mount, state.next_ref, state.next_peer
    )];
    for namespace in state.namespaces.values() {
        lines.push(format!(
            "N\t{}\t{}\t{}",
            namespace.id,
            escape(&namespace.name),
            namespace.root
        ));
    }
    for mount in state.mounts.values() {
        lines.push(format!(
            "M\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            mount.id,
            mount.namespace,
            mount.parent.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string()),
            escape(&mount.name),
            escape(&mount.fs_key),
            u8::from(mount.read_only),
            mount.propagation.encode(),
            mount.state.encode(),
            mount.refs,
            mount.generation,
            mount.origin.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string()),
            tree::path_of(state, mount.id).unwrap_or_else(|_| "?".to_string())
        ));
    }
    for reference in state.refs.values() {
        lines.push(format!(
            "R\t{}\t{}\t{}",
            reference.id, reference.mount, reference.generation
        ));
    }
    for operation in state.operations.values() {
        let mounts = operation.mounts.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        lines.push(format!("O\t{}\t{}", escape(&operation.operation), mounts));
    }
    for event in state.events.values() {
        lines.push(format!(
            "E\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            escape(&event.operation),
            event.source_namespace,
            event.source_parent,
            event.source_mount.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string()),
            escape(&event.name),
            escape(&event.fs_key),
            u8::from(event.read_only),
            event.propagation.encode(),
            event.status().encode(),
        ));
        for delivery in &event.deliveries {
            lines.push(format!(
                "D\t{}\t{}\t{}\t{}\t{}\t{}",
                escape(&event.operation),
                delivery.index,
                delivery.target_parent,
                delivery.state.encode(),
                delivery.mount.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string()),
                delivery.note.as_deref().map(escape).unwrap_or_else(|| "-".to_string()),
            ));
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

fn field<'a>(fields: &'a [&str], index: usize, line: usize) -> Result<&'a str, LedgerError> {
    fields.get(index).copied().ok_or_else(|| {
        LedgerError::CorruptCheckpoint(format!("line {line} missing field {index}"))
    })
}

fn number<T: std::str::FromStr>(value: &str, label: &str, line: usize) -> Result<T, LedgerError> {
    value.parse::<T>().map_err(|_| {
        LedgerError::CorruptCheckpoint(format!("line {line} invalid {label}: {value}"))
    })
}

pub fn decode(input: &str) -> Result<State, LedgerError> {
    let mut lines = input.lines().enumerate();
    let (header_line, header) = lines
        .next()
        .ok_or_else(|| LedgerError::CorruptCheckpoint("empty checkpoint".to_string()))?;
    let header: Vec<_> = header.split('\t').collect();
    if field(&header, 0, header_line + 1)? != "MOUNTLEDGER" {
        return Err(LedgerError::CorruptCheckpoint("missing header".to_string()));
    }
    let version: u32 = number(field(&header, 1, 1)?, "version", 1)?;
    if version != 1 && version != 2 && version != VERSION {
        return Err(LedgerError::UnsupportedCheckpoint(version));
    }
    let mut state = State {
        next_namespace: number(field(&header, 2, 1)?, "next namespace", 1)?,
        next_mount: number(field(&header, 3, 1)?, "next mount", 1)?,
        next_ref: number(field(&header, 4, 1)?, "next reference", 1)?,
        next_peer: if version == 1 {
            1
        } else {
            number(field(&header, 5, 1)?, "next peer", 1)?
        },
        ..State::default()
    };
    for (zero_line, raw) in lines {
        let line = zero_line + 1;
        if raw.trim().is_empty() {
            continue;
        }
        let fields: Vec<_> = raw.split('\t').collect();
        match field(&fields, 0, line)? {
            "N" => {
                let namespace = Namespace {
                    id: number(field(&fields, 1, line)?, "namespace id", line)?,
                    name: unescape(field(&fields, 2, line)?)?,
                    root: number(field(&fields, 3, line)?, "root mount", line)?,
                };
                if state.namespaces.insert(namespace.id, namespace).is_some() {
                    return Err(LedgerError::CorruptCheckpoint(format!(
                        "line {line} duplicate namespace"
                    )));
                }
            }
            "M" => {
                let id = number(field(&fields, 1, line)?, "mount id", line)?;
                let parent = match field(&fields, 3, line)? {
                    "-" => None,
                    raw => Some(number(raw, "parent mount", line)?),
                };
                let propagation = if version == 1 {
                    Propagation::Private
                } else {
                    Propagation::decode(field(&fields, 7, line)?)?
                };
                let state_index = if version == 1 { 7 } else { 8 };
                let refs_index = state_index + 1;
                let generation_index = refs_index + 1;
                let origin_index = generation_index + 1;
                let origin = if version == 1 {
                    None
                } else {
                    match field(&fields, origin_index, line)? {
                        "-" => None,
                        raw => Some(number(raw, "origin", line)?),
                    }
                };
                let mount = Mount {
                    id,
                    namespace: number(field(&fields, 2, line)?, "mount namespace", line)?,
                    parent,
                    name: unescape(field(&fields, 4, line)?)?,
                    fs_key: unescape(field(&fields, 5, line)?)?,
                    read_only: field(&fields, 6, line)? == "1",
                    propagation,
                    state: MountState::decode(field(&fields, state_index, line)?)?,
                    refs: number(field(&fields, refs_index, line)?, "reference count", line)?,
                    generation: number(field(&fields, generation_index, line)?, "generation", line)?,
                    origin,
                };
                if state.mounts.insert(id, mount).is_some() {
                    return Err(LedgerError::CorruptCheckpoint(format!("line {line} duplicate mount")));
                }
            }
            "R" if version >= 2 => {
                let reference = OpenRef {
                    id: number(field(&fields, 1, line)?, "reference id", line)?,
                    mount: number(field(&fields, 2, line)?, "reference mount", line)?,
                    generation: number(field(&fields, 3, line)?, "reference generation", line)?,
                };
                state.refs.insert(reference.id, reference);
            }
            "O" if version >= 2 => {
                let operation = unescape(field(&fields, 1, line)?)?;
                let mounts = if field(&fields, 2, line)?.is_empty() {
                    Vec::new()
                } else {
                    field(&fields, 2, line)?
                        .split(',')
                        .map(|value| number(value, "operation mount", line))
                        .collect::<Result<Vec<_>, _>>()?
                };
                state.operations.insert(operation.clone(), OperationRecord { operation, mounts });
            }
            "E" if version >= 3 => {
                let operation = unescape(field(&fields, 1, line)?)?;
                let event = PropagationEvent {
                    operation: operation.clone(),
                    source_namespace: number(field(&fields, 2, line)?, "event namespace", line)?,
                    source_parent: number(field(&fields, 3, line)?, "event source parent", line)?,
                    source_mount: match field(&fields, 4, line)? {
                        "-" => None,
                        raw => Some(number(raw, "event source mount", line)?),
                    },
                    name: unescape(field(&fields, 5, line)?)?,
                    fs_key: unescape(field(&fields, 6, line)?)?,
                    read_only: field(&fields, 7, line)? == "1",
                    propagation: Propagation::decode(field(&fields, 8, line)?)?,
                    deliveries: Vec::new(),
                };
                // Field 9 is the encoded rollup status; it is recomputed from deliveries.
                if state.events.insert(operation.clone(), event).is_some() {
                    return Err(LedgerError::CorruptCheckpoint(format!(
                        "line {line} duplicate propagation event"
                    )));
                }
            }
            "D" if version >= 3 => {
                let operation = unescape(field(&fields, 1, line)?)?;
                let delivery = Delivery {
                    index: number(field(&fields, 2, line)?, "delivery index", line)?,
                    target_parent: number(field(&fields, 3, line)?, "delivery target", line)?,
                    state: DeliveryState::decode(field(&fields, 4, line)?)?,
                    mount: match field(&fields, 5, line)? {
                        "-" => None,
                        raw => Some(number(raw, "delivery mount", line)?),
                    },
                    note: match field(&fields, 6, line)? {
                        "-" => None,
                        raw => Some(unescape(raw)?),
                    },
                };
                let event = state.events.get_mut(&operation).ok_or_else(|| {
                    LedgerError::CorruptCheckpoint(format!(
                        "line {line} delivery references unknown event {operation}"
                    ))
                })?;
                event.deliveries.push(delivery);
            }
            kind => {
                return Err(LedgerError::CorruptCheckpoint(format!(
                    "line {line} unsupported record {kind}"
                )))
            }
        }
    }
    for event in state.events.values_mut() {
        event.deliveries.sort_by_key(|delivery| delivery.index);
    }
    if version == 1 {
        state.next_peer = state
            .mounts
            .values()
            .filter_map(|mount| match mount.propagation {
                Propagation::Shared(group) => Some(group + 1),
                _ => None,
            })
            .max()
            .unwrap_or(1);
    }
    validate(&state)?;
    Ok(state)
}

pub fn validate(state: &State) -> Result<(), LedgerError> {
    // ID counters are monotonic allocators: every live row was handed an id from
    // the counter and the counter only grows (deleted rows never reuse ids), so a
    // counter at or below the largest id in its table signals a tampered header
    // that would cause id reuse and overwrite of existing mounts/namespaces.
    if state.next_namespace <= state.namespaces.keys().next_back().copied().unwrap_or(0) {
        return Err(LedgerError::CorruptCheckpoint(format!(
            "next_namespace {} is not ahead of namespace ids",
            state.next_namespace
        )));
    }
    if state.next_mount <= state.mounts.keys().next_back().copied().unwrap_or(0) {
        return Err(LedgerError::CorruptCheckpoint(format!(
            "next_mount {} is not ahead of mount ids",
            state.next_mount
        )));
    }
    if state.next_ref <= state.refs.keys().next_back().copied().unwrap_or(0) {
        return Err(LedgerError::CorruptCheckpoint(format!(
            "next_ref {} is not ahead of reference ids",
            state.next_ref
        )));
    }
    let max_peer_group = state
        .mounts
        .values()
        .filter_map(|mount| match mount.propagation {
            Propagation::Shared(group) | Propagation::Slave { master: group } => Some(group),
            Propagation::Private => None,
        })
        .max()
        .unwrap_or(0);
    if state.next_peer <= max_peer_group {
        return Err(LedgerError::CorruptCheckpoint(format!(
            "next_peer {} is not ahead of propagation group ids",
            state.next_peer
        )));
    }
    let mut roots = BTreeMap::new();
    for namespace in state.namespaces.values() {
        let root = state.mounts.get(&namespace.root).ok_or_else(|| {
            LedgerError::CorruptCheckpoint(format!("namespace {} root is missing", namespace.id))
        })?;
        if root.namespace != namespace.id || root.parent.is_some() || root.state != MountState::Visible {
            return Err(LedgerError::CorruptCheckpoint(format!(
                "namespace {} has invalid root {}",
                namespace.id, namespace.root
            )));
        }
        roots.insert(namespace.root, namespace.id);
    }
    for mount in state.mounts.values() {
        if !state.namespaces.contains_key(&mount.namespace) {
            return Err(LedgerError::CorruptCheckpoint(format!(
                "mount {} has unknown namespace {}",
                mount.id, mount.namespace
            )));
        }
        if let Some(parent) = mount.parent {
            let parent = state.mounts.get(&parent).ok_or_else(|| {
                LedgerError::CorruptCheckpoint(format!("mount {} parent is missing", mount.id))
            })?;
            if parent.namespace != mount.namespace {
                return Err(LedgerError::CorruptCheckpoint(format!(
                    "mount {} crosses namespace",
                    mount.id
                )));
            }
        }
        let actual = state.refs.values().filter(|reference| reference.mount == mount.id).count() as u64;
        if actual != mount.refs {
            return Err(LedgerError::CorruptCheckpoint(format!(
                "mount {} reference count {} != {}",
                mount.id, mount.refs, actual
            )));
        }
    }
    for reference in state.refs.values() {
        let mount = state.mounts.get(&reference.mount).ok_or_else(|| {
            LedgerError::CorruptCheckpoint(format!("reference {} mount is missing", reference.id))
        })?;
        if mount.generation != reference.generation {
            return Err(LedgerError::CorruptCheckpoint(format!(
                "reference {} generation mismatch",
                reference.id
            )));
        }
    }
    for event in state.events.values() {
        let mut indexes = BTreeSet::new();
        for delivery in &event.deliveries {
            if !indexes.insert(delivery.index) {
                return Err(LedgerError::CorruptCheckpoint(format!(
                    "event {} has duplicate delivery index {}",
                    event.operation, delivery.index
                )));
            }
            if delivery.state == DeliveryState::Applied && delivery.mount.is_none() {
                return Err(LedgerError::CorruptCheckpoint(format!(
                    "event {} applied delivery {} is missing its mount identity",
                    event.operation, delivery.index
                )));
            }
        }
    }
    let _ = tree::path_index(state)?;
    let mut graph = BTreeMap::<u64, BTreeSet<u64>>::new();
    let shared: BTreeSet<_> = state
        .mounts
        .values()
        .filter_map(|mount| match mount.propagation {
            Propagation::Shared(group) => Some(group),
            _ => None,
        })
        .collect();
    for mount in state.mounts.values() {
        if let Propagation::Slave { master } = mount.propagation {
            if !shared.contains(&master) {
                return Err(LedgerError::CorruptCheckpoint(format!(
                    "mount {} references unknown master group {}",
                    mount.id, master
                )));
            }
            graph.entry(master).or_default();
        }
    }
    Ok(())
}

pub fn save_atomic(state: &State, path: &Path) -> Result<(), LedgerError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = temporary_path(path);
    fs::write(&temp, encode(state))?;
    if state.failpoints.contains("checkpoint.after_write") {
        let _ = fs::remove_file(&temp);
        return Err(LedgerError::Failed("checkpoint.after_write".to_string()));
    }
    fs::rename(&temp, path)?;
    Ok(())
}

fn temporary_path(path: &Path) -> PathBuf {
    let file = path.file_name().and_then(|name| name.to_str()).unwrap_or("checkpoint");
    path.with_file_name(format!(".{file}.mountledger.tmp"))
}

pub fn load(path: &Path) -> Result<State, LedgerError> {
    decode(&fs::read_to_string(path)?)
}

