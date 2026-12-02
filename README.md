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
cargo run -- run examples/replay.ml
```

The line protocol also accepts commands on standard input. Names and paths may be quoted with double quotes. Every mutating mount request carries an operation ID; retrying the same operation returns the original mount identities instead of applying the event again.

## Propagation reliability

A `mount` that fans out to several namespaces commits each recipient as soon as its replica is created. A recipient that fails transiently (for example the `propagation.after_first` failpoint) is **not** rolled back: the already applied targets keep their mount identities, and the unfinished recipients are stored as a durable, replayable propagation event.

The first call returns an explicit manifest. Its first line keeps the historical `mounts=<ids>` list of applied identities and appends `pending=<target parent ids>` (and `cancelled=<...>` when applicable); a following `manifest ...` line spells out `applied`, `pending`, `cancelled`, `status` (`partial`|`complete`|`cancelled`) and whether the call resumed an event, followed by bare `pending=`/`cancelled=` lists.

Retrying the same `mount NS PATH FS OP ...` operation ID (or `replay OP`) drives only the pending deliveries of the recorded event; applied instances are never rebuilt and keep their original mount IDs and origin links. A pending event survives `checkpoint`/`reopen`.

When the source mount of an unfinished event is unmounted (revoked), its pending deliveries are converted into **cancellation records** with reason `source-revoked`; when a delivery's own recipient parent is revoked first (possible with nested shared parents), that delivery is cancelled with reason `target-parent-revoked`. A later retry reports the cancellation and never creates the missing replicas. Checkpoints encode the event log (`E`/`D` records, format version 3) and still read version 1 and 2 checkpoints; `validate` checks delivery state and identity consistency, and verifies that ID counters stay ahead of their tables so a tampered header cannot reuse mount ids.

The replay state is inspectable through:

- `events [OP]` — the event log with per-delivery `event`/`delivery` lines;
- `pending` — the outstanding replay queue;
- `cancellations` — all cancellation records;
- `view NS events` — events that originate in or deliver into `NS`;
- `unmount NS PATH [local|propagate]` also prints `cancellation operation=... reason=... targets=...` lines when revocation terminalises pending events.

## Protocol summary

- `namespace create NAME`
- `namespace clone SOURCE NAME shared|private`
- `propagation NS PATH private|shared|slave [MASTER_GROUP]`
- `mount NS PATH FS_KEY OPERATION [ro] [private|shared:N|slave:N]`
- `unmount NS PATH [local|propagate]`
- `open NS PATH`, `inspect-ref ID`, `close ID`
- `view NS [events]`, `events [OPERATION]`, `pending`, `cancellations`, `replay OPERATION`, `validate`
- `checkpoint PATH`, `reopen PATH`
- `failpoint on|off propagation.after_first|checkpoint.after_write`

`view` contains stable namespace paths, mount identities, backing keys, read-only flags, propagation roles, reference counts, and origins. Unmount removes a path from new lookup immediately. A detached mount with open references stays inspectable until the last reference closes. Checkpoints use an atomic temporary-file replacement and validate namespace ownership, tree structure, visible path uniqueness, propagation masters, and reference accounting before a reopened state becomes active.

## Performance workload

`tools/workload.rs` is a repeatable propagation workload with an independent correctness condition: after `N` source mounts, both peer views must have exactly `N + 1` visible entries. It can be compiled against the library without adding dependencies:

```sh
cargo run --example workload -- 2000
```

or directly with rustc:

```sh
rustc --edition=2021 tools/workload.rs -L target/debug/deps --extern mountledger=target/debug/libmountledger.rlib -o target/workload
target/workload 2000
```

