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

## Performance workload

`tools/workload.rs` is a repeatable propagation workload with an independent correctness condition: after `N` source mounts, both peer views must have exactly `N + 1` visible entries. It compiles against the library without adding dependencies:

```sh
cargo run --example workload -- 2000
```

The same workload then mounts the tracked shared group alongside increasing numbers of unrelated shared mount groups and reports `inspections_per_propagation`, fed by the runtime-only `State::propagation_inspections` counter. Receiver resolution is backed by three derived indexes (`peer_members`, `slave_members`, `child_by_name`) rather than a scan of the whole mount table, so the number of mounts inspected for one propagation stays constant while the mount table grows:

```text
unrelated_groups=0    total_mounts=2    inspections_per_propagation=3
unrelated_groups=50   total_mounts=52   inspections_per_propagation=3
unrelated_groups=500  total_mounts=502  inspections_per_propagation=3
unrelated_groups=2000 total_mounts=2002 inspections_per_propagation=3
```

The indexes are maintained incrementally on every propagation role change, mount, unmount, reclaim and namespace clone. Checkpoints persist only the mount table; on `reopen` the indexes are rebuilt from it and every receiver set is checked against the full-table reference (`propagation::reference_receivers`) by the recovery tests.

