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
cargo run -- run examples/deferred-reopen.ml
cargo run -- run examples/mixed-clone.ml
```

## Mixed subtree cloning

`namespace clone SOURCE NAME shared` copies the whole tree and preserves every
mount's propagation identity (shared peer-group ids and slave master ids are
shared with the source topology), while `... private` cuts propagation for the
whole tree. `namespace clone-mixed` (or `namespace clone SOURCE NAME mixed ...`)
combines both at subtree granularity:

- Every mount **not** covered by a listed path inherits the source mount's
  propagation identity verbatim, so shared and slave regions keep synchronizing
  with the source after the clone.
- Each listed path is a private subtree: the mount at that path and **all of its
  descendants** are copied as `private`, cutting both peer and slave
  relationships. Nested or overlapping listings are merged as a union. Listing
  `/` makes the entire clone private.
- The clone is atomic: all listed paths are resolved and the complete old-to-new
  mount mapping is built before any record is committed; a missing path, a name
  collision, or an injected mapping failure (`failpoint on clone.after_map`)
  rolls the whole `State` back, leaving no namespace, mounts, or id-counter
  advance behind.

```sh
cargo run -- run examples/mixed-clone.ml
```

The line protocol also accepts commands on standard input. Names and paths may be quoted with double quotes. Every mutating mount request carries an operation ID; retrying the same operation returns the original mount identities instead of applying the event again.

## Protocol summary

- `namespace create NAME`
- `namespace clone SOURCE NAME shared|private`
- `namespace clone-mixed SOURCE NAME PRIVATE_PATH [PRIVATE_PATH ...]` (equivalent: `namespace clone SOURCE NAME mixed PRIVATE_PATH [...]`; `namespace clone SOURCE NAME shared PRIVATE_PATH [...]` also carves the listed subtrees out of a shared inheritance)
- `propagation NS PATH private|shared|slave [MASTER_GROUP]`
- `mount NS PATH FS_KEY OPERATION [ro] [private|shared:N|slave:N]`
- `unmount NS PATH [local|propagate]`
- `open NS PATH`, `inspect-ref ID`, `close ID`
- `view NS`, `validate`
- `checkpoint PATH`, `reopen PATH`
- `failpoint on|off propagation.after_first|checkpoint.after_write`

`view` contains stable namespace paths, mount identities, backing keys, read-only flags, propagation roles, reference counts, and origins. Unmount removes a path from new lookup immediately. A detached mount with open references stays inspectable until the last reference closes. Checkpoints use an atomic temporary-file replacement and validate namespace ownership, tree structure, visible path uniqueness, propagation masters, and reference accounting before a reopened state becomes active.

## Performance workload

`tools/workload.rs` is a repeatable propagation workload with an independent correctness condition: after `N` source mounts, both peer views must have exactly `N + 1` visible entries. It can be compiled against the library without adding dependencies:

```sh
rustc --edition=2021 tools/workload.rs -L target/debug/deps --extern mountledger=target/debug/libmountledger.rlib -o target/workload
target/workload 2000
```

