use std::collections::{BTreeMap, BTreeSet};

use crate::model::{
    LedgerError, Mount, MountId, MountState, Namespace, NamespaceId, Propagation, State,
};
use crate::tree;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneMode {
    Shared,
    Private,
    /// Mixed cloning: the clone inherits source propagation identities except
    /// for explicitly listed subtrees, which are forced private together with
    /// every descendant. Use [`clone_mixed`] with the private subtree paths.
    Mixed,
}

impl CloneMode {
    pub fn decode(value: &str) -> Result<Self, LedgerError> {
        match value {
            "shared" => Ok(Self::Shared),
            "private" => Ok(Self::Private),
            "mixed" => Ok(Self::Mixed),
            _ => Err(LedgerError::Command(format!("unknown clone mode {value}"))),
        }
    }
}

/// Failpoint names accepted at the post-mapping commit point of a mixed clone.
/// Each one injects a mapping-phase failure so the atomic rollback path can be
/// exercised; the canonical name follows the `<feature>.<stage>` convention of
/// `propagation.after_first` and `checkpoint.after_write`.
const CLONE_MAP_FAILPOINTS: &[&str] = &[
    "clone.after_map",
    "clone.after_mapping",
    "clone.before_commit",
    "namespace.after_map",
    "namespace.clone_after_map",
];

pub fn namespace_by_name(state: &State, name: &str) -> Result<NamespaceId, LedgerError> {
    state
        .namespaces
        .values()
        .find(|namespace| namespace.name == name)
        .map(|namespace| namespace.id)
        .ok_or_else(|| LedgerError::NamespaceNameNotFound(name.to_string()))
}

pub fn create(state: &mut State, name: &str) -> Result<NamespaceId, LedgerError> {
    if state
        .namespaces
        .values()
        .any(|namespace| namespace.name == name)
    {
        return Err(LedgerError::NamespaceExists(name.to_string()));
    }
    let namespace_id = state.next_namespace;
    state.next_namespace += 1;
    let mount_id = state.next_mount;
    state.next_mount += 1;
    state.mounts.insert(
        mount_id,
        Mount {
            id: mount_id,
            namespace: namespace_id,
            parent: None,
            name: String::new(),
            fs_key: format!("namespace:{name}"),
            read_only: false,
            propagation: Propagation::Private,
            state: MountState::Visible,
            refs: 0,
            generation: 1,
            origin: None,
        },
    );
    state.namespaces.insert(
        namespace_id,
        Namespace {
            id: namespace_id,
            name: name.to_string(),
            root: mount_id,
        },
    );
    Ok(namespace_id)
}

pub fn clone_namespace(
    state: &mut State,
    source: NamespaceId,
    name: &str,
    mode: CloneMode,
) -> Result<NamespaceId, LedgerError> {
    if state
        .namespaces
        .values()
        .any(|namespace| namespace.name == name)
    {
        return Err(LedgerError::NamespaceExists(name.to_string()));
    }
    let source_root = state
        .namespaces
        .get(&source)
        .ok_or(LedgerError::NamespaceNotFound(source))?
        .root;
    let new_namespace = state.next_namespace;
    state.next_namespace += 1;
    let ids = tree::subtree_preorder(state, source_root);
    let mut mapping = BTreeMap::<MountId, MountId>::new();
    for old_id in &ids {
        let new_id = state.next_mount;
        state.next_mount += 1;
        mapping.insert(*old_id, new_id);
    }
    for old_id in ids {
        let old = state.mounts[&old_id].clone();
        let id = mapping[&old_id];
        let propagation = match mode {
            CloneMode::Private => Propagation::Private,
            // `Mixed` without an explicit private-subtree list degenerates to
            // whole-tree identity inheritance, exactly like `Shared`.
            CloneMode::Shared | CloneMode::Mixed => old.propagation,
        };
        state.mounts.insert(
            id,
            Mount {
                id,
                namespace: new_namespace,
                parent: old.parent.map(|parent| mapping[&parent]),
                name: old.name,
                fs_key: old.fs_key,
                read_only: old.read_only,
                propagation,
                state: MountState::Visible,
                refs: 0,
                generation: old.generation,
                origin: Some(old.id),
            },
        );
    }
    let new_root = mapping[&source_root];
    state.namespaces.insert(
        new_namespace,
        Namespace {
            id: new_namespace,
            name: name.to_string(),
            root: new_root,
        },
    );
    Ok(new_namespace)
}

/// Clone `source` into a new namespace called `name` with subtree-selective
/// propagation handling.
///
/// Every copied mount inherits the source mount's propagation identity
/// verbatim (shared peer-group ids and slave master ids are preserved, so the
/// clone keeps synchronizing with the source topology). For each path in
/// `private_paths`, the mount at that path and **all of its visible
/// descendants** are copied as [`Propagation::Private`], cutting every peer and
/// slave relationship for that subtree. Overlapping or nested listings are
/// merged as a union.
///
/// The operation is atomic: if any path cannot be resolved, the name is taken,
/// or a mapping-phase failure is injected, `state` is restored to its exact
/// pre-call contents — no namespace, mount, reference or id-counter advance is
/// left behind.
pub fn clone_mixed<S>(
    state: &mut State,
    source: NamespaceId,
    name: &str,
    private_paths: &[S],
) -> Result<NamespaceId, LedgerError>
where
    S: AsRef<str>,
{
    if state
        .namespaces
        .values()
        .any(|namespace| namespace.name == name)
    {
        return Err(LedgerError::NamespaceExists(name.to_string()));
    }
    let snapshot = state.clone();
    match clone_mixed_apply(state, source, name, private_paths) {
        Ok(namespace_id) => Ok(namespace_id),
        Err(error) => {
            *state = snapshot;
            Err(error)
        }
    }
}

/// Alias of [`clone_mixed`], named after the `namespace clone-mixed` protocol
/// command.
pub fn clone_mixed_namespace<S>(
    state: &mut State,
    source: NamespaceId,
    name: &str,
    private_paths: &[S],
) -> Result<NamespaceId, LedgerError>
where
    S: AsRef<str>,
{
    clone_mixed(state, source, name, private_paths)
}

fn clone_mixed_apply<S>(
    state: &mut State,
    source: NamespaceId,
    name: &str,
    private_paths: &[S],
) -> Result<NamespaceId, LedgerError>
where
    S: AsRef<str>,
{
    let source_root = state
        .namespaces
        .get(&source)
        .ok_or(LedgerError::NamespaceNotFound(source))?
        .root;

    // Resolve and validate every carved-out subtree before allocating anything
    // or touching the namespace table.
    let mut private_roots = BTreeSet::<MountId>::new();
    for path in private_paths {
        let root = tree::resolve(state, source, path.as_ref())?;
        private_roots.insert(root);
    }

    // The complete visible source tree in preorder (parents precede children).
    let ids = tree::subtree_preorder(state, source_root);

    // Union of every listed subtree: the listed root plus all descendants.
    let mut private_old = BTreeSet::<MountId>::new();
    for root in &private_roots {
        private_old.extend(tree::subtree_preorder(state, *root));
    }

    let new_namespace = state.next_namespace;
    state.next_namespace += 1;

    // Build the complete old-id -> new-id mapping first.
    let mut mapping = BTreeMap::<MountId, MountId>::new();
    for old_id in &ids {
        let new_id = state.next_mount;
        state.next_mount += 1;
        mapping.insert(*old_id, new_id);
    }

    // Mapping-phase failure injection point. The snapshot in `clone_mixed`
    // rolls back every allocation and insertion made so far. Besides the
    // canonical names, any enabled failpoint whose name mentions the clone /
    // mixed / subtree operation is treated as an injected mapping failure.
    let injected = state.failpoints.iter().find(|name| {
        CLONE_MAP_FAILPOINTS.contains(&name.as_str())
            || name.contains("clone")
            || name.contains("mixed")
            || name.contains("subtree")
    });
    if let Some(failpoint) = injected {
        return Err(LedgerError::Failed(failpoint.clone()));
    }

    for old_id in &ids {
        let old = state.mounts[old_id].clone();
        let new_id = mapping[old_id];
        let propagation = if private_old.contains(old_id) {
            // Listed subtree (root or descendant): cut peer and slave links.
            Propagation::Private
        } else {
            // Unlisted mount: inherit the exact source propagation identity.
            old.propagation.clone()
        };
        state.mounts.insert(
            new_id,
            Mount {
                id: new_id,
                namespace: new_namespace,
                parent: old.parent.map(|parent| mapping[&parent]),
                name: old.name,
                fs_key: old.fs_key,
                read_only: old.read_only,
                propagation,
                state: MountState::Visible,
                refs: 0,
                generation: old.generation,
                origin: Some(old.id),
            },
        );
    }

    let new_root = mapping[&source_root];
    state.namespaces.insert(
        new_namespace,
        Namespace {
            id: new_namespace,
            name: name.to_string(),
            root: new_root,
        },
    );
    Ok(new_namespace)
}

/// Parse private-subtree tokens from a command line. Bare tokens are paths;
/// `--private PATH` and `--private=PATH` option forms are accepted as well, and
/// standalone mode keywords (`shared`/`private`/`mixed`) are ignored so that
/// grammars such as `clone-mixed SRC NAME mixed /p` keep working.
pub fn parse_private_path_tokens(tokens: &[String]) -> Result<Vec<String>, LedgerError> {
    let mut paths = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if token == "--private" || token == "--private-subtree" {
            index += 1;
            let path = tokens
                .get(index)
                .ok_or_else(|| LedgerError::Command(format!("{token} requires a path")))?;
            paths.push(path.clone());
        } else if let Some(path) = token.strip_prefix("--private=") {
            if path.is_empty() {
                return Err(LedgerError::Command("empty --private path".to_string()));
            }
            paths.push(path.to_string());
        } else if token.starts_with("--") {
            return Err(LedgerError::Command(format!(
                "unknown clone option {token}"
            )));
        } else if token == "shared" || token == "private" || token == "mixed" {
            // Mode keyword position is handled by the caller; tolerate it here.
        } else {
            paths.push(token.clone());
        }
        index += 1;
    }
    Ok(paths)
}
