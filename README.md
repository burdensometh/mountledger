# MountLedger

MountLedger is a non-privileged model of container mount namespaces. It keeps mount instances, shared peer groups, one-way slave relationships, read-only inheritance, open references, deferred unmounts, and restartable checkpoints in one deterministic runtime. It never calls the host mount API, so the complete behavior can run in an ordinary Linux container.

## Build and test

```sh
cargo build --all-targets
cargo test --all-targets
```

Run a scenario:

```sh
cargo run -- run examples/shared-clone.ml
cargo run -- run examples/subtree-clone.ml
cargo run -- run examples/deferred-reopen.ml
```

The line protocol also accepts commands on standard input. Names and paths may be quoted with double quotes. Every mutating mount request carries an operation ID; retrying the same operation returns the original mount identities instead of applying the event again.

## Protocol summary

- `namespace create NAME`
- `namespace clone SOURCE NAME shared|private`
- `namespace clone SOURCE PATH NAME shared|private` — clone the visible subtree at `PATH` as a new root (also spelled `namespace clone-subtree SOURCE PATH NAME MODE`)
- `propagation NS PATH private|shared|slave [MASTER_GROUP]`
- `mount NS PATH FS_KEY OPERATION [ro] [private|shared:N|slave:N]`
- `unmount NS PATH [local|propagate]`
- `open NS PATH`, `inspect-ref ID`, `close ID`
- `view NS`, `validate`
- `checkpoint PATH`, `reopen PATH`
- `failpoint on|off propagation.after_first|checkpoint.after_write`

`view` contains stable namespace paths, mount identities, backing keys, read-only flags, propagation roles, reference counts, and origins. Unmount removes a path from new lookup immediately. A detached mount with open references stays inspectable until the last reference closes. Checkpoints use an atomic temporary-file replacement and validate namespace ownership, tree structure, visible path uniqueness, propagation masters, and reference accounting before a reopened state becomes active.

### Subtree clones

A whole-namespace clone copies the entire tree. When a namespace is large and only
one subtree is needed, `namespace clone SOURCE PATH NAME MODE` copies the visible
tree rooted at `PATH` into a fresh namespace instead:

- The clone's root is the copy of the anchor mount, and that copy has no parent,
  so nothing in the new namespace points back at the source tree.
- Descendants keep their paths relative to the anchor, names, backing keys,
  read-only flags, generation counters, and `origin` links.
- Shared peer groups inside the subtree are snapshotted: each group gets a fresh
  identifier used consistently by every cloned member, so sharing still works
  inside the clone while peer and slave propagation to the source namespace is
  severed. A clone never joins the source's group, and the source's later mounts
  or unmounts of same-named paths do not change the clone's view. A slave of a
  master group not defined inside the subtree becomes private.
- `shared` keeps those snapshotted groups; `private` demotes every cloned mount
  to private propagation, exactly like a whole-namespace private clone.
- The operation is transactional: namespace, mount, and peer-group identifiers are
  counted before anything is allocated. If capacity is insufficient the command
  fails with a capacity error, consumes no identifiers, and leaves no partial
  mounts or namespace behind.

## Performance workload

`tools/workload.rs` is a repeatable propagation workload with an independent correctness condition: after `N` source mounts, both peer views must have exactly `N + 1` visible entries. It can be compiled against the library without adding dependencies:

```sh
rustc --edition=2021 tools/workload.rs -L target/debug/deps --extern mountledger=target/debug/libmountledger.rlib -o target/workload
target/workload 2000
```

