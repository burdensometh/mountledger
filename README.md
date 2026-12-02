# MountLedger

MountLedger is a non-privileged model of container mount namespaces. It keeps mount instances, shared peer groups, one-way slave relationships, multi-level slave chains, read-only inheritance, open references, deferred unmounts, and restartable checkpoints in one deterministic runtime. It never calls the host mount API, so the complete behavior can run in an ordinary Linux container.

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

The line protocol also accepts commands on standard input. Names and paths may be quoted with double quotes. Every mutating mount request carries an operation ID; retrying the same operation returns the original mount identities instead of applying the event again.

## Protocol summary

- `namespace create NAME`
- `namespace clone SOURCE NAME shared|private`
- `propagation NS PATH private|shared|slave [MASTER_GROUP]`
- `mount NS PATH FS_KEY OPERATION [ro] [private|shared:N|slave:N]`
- `unmount NS PATH [local|propagate]`
- `open NS PATH`, `inspect-ref ID`, `close ID`
- `view NS`, `validate`
- `checkpoint PATH`, `reopen PATH`
- `failpoint on|off propagation.after_first|checkpoint.after_write`

`view` contains stable namespace paths, mount identities, backing keys, read-only flags, propagation roles, reference counts, and origins. Unmount removes a path from new lookup immediately. A detached mount with open references stays inspectable until the last reference closes. Checkpoints use an atomic temporary-file replacement and validate namespace ownership, tree structure, visible path uniqueness, propagation masters, and reference accounting before a reopened state becomes active.

## Propagation graph

Every shared or slave mount belongs to a peer group. A shared mount receives every event published in its group; a slave mount belongs to its own group and receives events from its master group, so slave relationships compose into chains of arbitrary depth. Events always travel master -> slave, level by level, and never flow back to a master.

- A group-level traversal visits each peer group once: a group reached through several converging paths expands a single time, so a mount instance on a converging (diamond) path is created exactly once.
- Adding a slave relation is rejected before it takes effect if it would close a cycle (including a self-loop); the existing graph and peer-group counters are left untouched.
- A read-only parent always yields a read-only instance, even when the propagated event itself is writable.
- The `slave` command reports the owning group alongside the master (`slave:MASTER:GROUP`); mount requests still accept the short `slave:MASTER` form and the ledger allocates the owning group when the event is applied. Checkpoint format v3 stores both ids; v1 and v2 checkpoints remain readable and are upgraded on reopen.

## Performance workload

`tools/workload.rs` is a repeatable propagation workload with an independent correctness condition: after `N` source mounts, both peer views must have exactly `N + 1` visible entries. It can be compiled against the library without adding dependencies:

```sh
rustc --edition=2021 tools/workload.rs -L target/debug/deps --extern mountledger=target/debug/libmountledger.rlib -o target/workload
target/workload 2000
```

