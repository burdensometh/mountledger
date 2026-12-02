use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use crate::model::{
    LedgerError, Mount, MountState, Namespace, OpenRef, OperationRecord, Propagation, State,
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
                    // v1 rows end at state; references, generations and
                    // origins were not recorded by that format.
                    refs: if version == 1 {
                        0
                    } else {
                        number(field(&fields, refs_index, line)?, "reference count", line)?
                    },
                    generation: if version == 1 {
                        1
                    } else {
                        number(field(&fields, generation_index, line)?, "generation", line)?
                    },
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
            kind => {
                return Err(LedgerError::CorruptCheckpoint(format!(
                    "line {line} unsupported record {kind}"
                )))
            }
        }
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
    // v1 and v2 checkpoints store slave roles without their owning peer
    // group; v3 records it explicitly. Allocate groups for legacy slaves so
    // the in-memory graph can propagate along multi-level slave chains. Skip
    // any group id already referenced in the checkpoint: next_peer is only a
    // lower bound, so collision must be checked explicitly.
    if version < VERSION {
        let mut used: BTreeSet<u64> = state
            .mounts
            .values()
            .filter_map(|mount| mount.propagation.group())
            .collect();
        for mount in state.mounts.values_mut() {
            if let Propagation::Slave { group: 0, master } = mount.propagation {
                while used.contains(&state.next_peer) {
                    state.next_peer += 1;
                }
                let group = state.next_peer;
                state.next_peer += 1;
                used.insert(group);
                mount.propagation = Propagation::Slave { group, master };
            }
        }
    }
    validate(&state)?;
    Ok(state)
}

pub fn validate(state: &State) -> Result<(), LedgerError> {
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
    let _ = tree::path_index(state)?;
    let mut groups: BTreeSet<u64> = BTreeSet::new();
    for mount in state.mounts.values() {
        if let Some(group) = mount.propagation.group() {
            groups.insert(group);
        }
    }
    // Slave edges run group -> master. Reject dangling masters, unallocated
    // slave groups, and any cycle: a reopened ledger must never hold a graph
    // that live commands are forbidden from creating.
    let mut edges: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for mount in state.mounts.values() {
        if let Propagation::Slave { group, master } = mount.propagation {
            if group == 0 {
                return Err(LedgerError::CorruptCheckpoint(format!(
                    "mount {} has an unallocated slave group",
                    mount.id
                )));
            }
            if !groups.contains(&master) {
                return Err(LedgerError::CorruptCheckpoint(format!(
                    "mount {} references unknown master group {}",
                    mount.id, master
                )));
            }
            edges.entry(group).or_default().insert(master);
            edges.entry(master).or_default();
        }
    }
    let mut indegree: BTreeMap<u64, usize> = groups.iter().map(|group| (*group, 0)).collect();
    for targets in edges.values() {
        for target in targets {
            *indegree.entry(*target).or_default() += 1;
        }
    }
    let mut queue: VecDeque<u64> = indegree
        .iter()
        .filter_map(|(group, degree)| (*degree == 0).then_some(*group))
        .collect();
    let mut visited = 0usize;
    while let Some(group) = queue.pop_front() {
        visited += 1;
        if let Some(targets) = edges.get(&group) {
            for target in targets {
                let degree = indegree.get_mut(target).expect("indegree tracked");
                *degree -= 1;
                if *degree == 0 {
                    queue.push_back(*target);
                }
            }
        }
    }
    if visited != groups.len() {
        return Err(LedgerError::CorruptCheckpoint(
            "propagation graph contains a cycle".to_string(),
        ));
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

