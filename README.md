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
cargo run -- run examples/drain-namespace.ml
```

The line protocol also accepts commands on standard input. Names and paths may be quoted with double quotes. Every mutating mount request carries an operation ID; retrying the same operation returns the original mount identities instead of applying the event again.

## Protocol summary

- `namespace create NAME`
- `namespace clone SOURCE NAME shared|private`
- `namespace drain NAME`
- `propagation NS PATH private|shared|slave [MASTER_GROUP]`
- `mount NS PATH FS_KEY OPERATION [ro] [private|shared:N|slave:N]`
- `unmount NS PATH [local|propagate]`
- `open NS PATH`, `inspect-ref ID`, `close ID`
- `view NS`, `validate`
- `checkpoint PATH`, `reopen PATH`
- `failpoint on|off propagation.after_first|checkpoint.after_write`

`view` contains stable namespace paths, mount identities, backing keys, read-only flags, propagation roles, reference counts, and origins. Its first line reports the namespace lifecycle state (`active` or `draining`). Unmount removes a path from new lookup immediately. A detached mount with open references stays inspectable until the last reference closes. Checkpoints use an atomic temporary-file replacement and validate namespace ownership, tree structure, visible path uniqueness, propagation masters, and reference accounting before a reopened state becomes active.

## Namespace draining

`namespace drain NAME` takes a namespace offline in two phases without breaking the references already held against it:

1. **Drain begins.** Every mount in the namespace is detached at once, so its paths leave new lookup immediately. Mounts with open references survive on their original mount identities and stay readable through `inspect-ref`; mounts without references are reclaimed. The namespace root remains as a detached placeholder and the namespace name stays reserved.
2. **New traffic is refused.** A draining namespace rejects `open`, `mount`, `propagation` changes, and `namespace clone` with a `draining` error. Shared and slave propagation skip its detached mounts, so no new mount can join through propagation; every other peer in the group keeps receiving events normally.
3. **Retirement.** When the last old reference closes, the remaining mounts and the namespace record are removed together. Only then is the name reusable, and a same-name `namespace create` receives a fresh namespace identity and fresh mount identities. A drain with no outstanding references retires immediately.

The `draining` state and pending old references are persisted in checkpoints (format version 3; versions 1 and 2 still reopen), so a reopened ledger keeps waiting on the same batch of old references before freeing the name. See `examples/drain-namespace.ml` for a complete scenario.

## Performance workload

`tools/workload.rs` is a repeatable propagation workload with an independent correctness condition: after `N` source mounts, both peer views must have exactly `N + 1` visible entries. It can be compiled against the library without adding dependencies:

```sh
rustc --edition=2021 tools/workload.rs -L target/debug/deps --extern mountledger=target/debug/libmountledger.rlib -o target/workload
target/workload 2000
```

