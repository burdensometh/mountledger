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
```

The line protocol also accepts commands on standard input. Names and paths may be quoted with double quotes. Every mutating mount request carries an operation ID. Operation IDs are scoped to the target namespace: two namespace clients may number their requests independently and reuse the same operation string without one request being mistaken for the other's retry. Retrying an operation inside its own namespace returns the original mount identities and propagation result instead of applying the event again. Reusing a committed operation ID with different content (path, filesystem key, read-only flag, or propagation role) is rejected.

## Protocol summary

- `namespace create NAME`
- `namespace clone SOURCE NAME shared|private`
- `namespace delete NAME`
- `propagation NS PATH private|shared|slave [MASTER_GROUP]`
- `mount NS PATH FS_KEY OPERATION [ro] [private|shared:N|slave:N]`
- `unmount NS PATH [local|propagate]`
- `open NS PATH`, `inspect-ref ID`, `close ID`
- `view NS`, `validate`
- `checkpoint PATH`, `reopen PATH`
- `failpoint on|off propagation.after_first|checkpoint.after_write`

`namespace delete` removes the namespace and its mounts, but refuses while any open reference points at them. The namespace's committed operation records are retained and stay bound to its internal namespace id. Recreating a namespace with the same name allocates a fresh id, so requests from the deleted incarnation can never be replayed against the new one; old records simply do not match it. Checkpoints persist this scoping (format version 3), and checkpoints written by older versions are still readable.

`view` contains stable namespace paths, mount identities, backing keys, read-only flags, propagation roles, reference counts, and origins. Unmount removes a path from new lookup immediately. A detached mount with open references stays inspectable until the last reference closes. Checkpoints use an atomic temporary-file replacement and validate namespace ownership, tree structure, visible path uniqueness, propagation masters, and reference accounting before a reopened state becomes active.

## Performance workload

`tools/workload.rs` is a repeatable propagation workload with an independent correctness condition: after `N` source mounts, both peer views must have exactly `N + 1` visible entries. It can be compiled against the library without adding dependencies:

```sh
rustc --edition=2021 tools/workload.rs -L target/debug/deps --extern mountledger=target/debug/libmountledger.rlib -o target/workload
target/workload 2000
```

