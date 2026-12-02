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
cargo run -- run examples/transfer-handoff.ml
```

The line protocol also accepts commands on standard input. Names and paths may be quoted with double quotes. Every mutating mount request carries an operation ID; retrying the same operation returns the original mount identities instead of applying the event again.

## Protocol summary

- `namespace create NAME`
- `namespace clone SOURCE NAME shared|private`
- `propagation NS PATH private|shared|slave [MASTER_GROUP]`
- `mount NS PATH FS_KEY OPERATION [ro] [private|shared:N|slave:N]`
- `unmount NS PATH [local|propagate]`
- `open NS PATH`, `inspect-ref ID`, `close ID`
- `transfer REF CLIENT TRANSFER_ID` (aliases `transfer-ref`, `ref-transfer`, `handoff`, `move-ref`, `give-ref`; also accepts `transfer REF TRANSFER_ID`, `transfer ref=REF client=CLIENT id=TRANSFER_ID`, and `reference transfer ...`)
- `transfers`
- `view NS`, `validate`
- `checkpoint PATH`, `reopen PATH`
- `failpoint on|off propagation.after_first|checkpoint.after_write`

`view` contains stable namespace paths, mount identities, backing keys, read-only flags, propagation roles, reference counts, and origins. Unmount removes a path from new lookup immediately. A detached mount with open references stays inspectable until the last reference closes. Checkpoints use an atomic temporary-file replacement and validate namespace ownership, tree structure, visible path uniqueness, propagation masters, and reference accounting before a reopened state becomes active.

## Reference transfer

An open reference can be handed to another local client without touching the mount instance it addresses:

- `transfer REF CLIENT TRANSFER_ID` atomically replaces reference `REF` with a freshly allocated reference number owned by `CLIENT`. The new reference points at the same mount and records the **same mount generation**, so it still reads a detached instance (`inspect-ref NEW` shows the original `mount=`, `generation=`, `fs=`, and `state=detached`).
- The old reference row is removed in the same step, so the old reference number is immediately invalid (`inspect-ref OLD` / `close OLD` report `reference OLD not found`). The mount's reference count is unchanged: one reference row replaces another.
- `TRANSFER_ID` is the durable transfer number (idempotency key). If the transfer receipt is lost, retrying the same command with the same transfer number returns the original new reference and the same audit fields; it allocates no reference and does not increase the reference count. Reusing a transfer number with different arguments is rejected as a transfer conflict.
- Transfer records are persisted in checkpoint format v3 (`T` rows) alongside the `R` reference rows. After `reopen`, transfers whose receipt was already confirmed by a retry and transfers still awaiting confirmation both present the identical ownership result: the old number stays dead, the new number inspects the preserved instance, and retrying the transfer number replays the same identity without double counting. Checkpoints written by v1/v2 builds remain readable and are upgraded on the next save. `validate` checks that every live transferred reference matches its record's mount and generation and that no invalidated old reference is resurrected.

## Performance workload

`tools/workload.rs` is a repeatable propagation workload with an independent correctness condition: after `N` source mounts, both peer views must have exactly `N + 1` visible entries. It can be compiled against the library without adding dependencies:

```sh
rustc --edition=2021 tools/workload.rs -L target/debug/deps --extern mountledger=target/debug/libmountledger.rlib -o target/workload
target/workload 2000
```

