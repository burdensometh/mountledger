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
cargo run -- run examples/backup-freeze.ml
```

The line protocol also accepts commands on standard input. Names and paths may be quoted with double quotes. Every mutating mount request carries an operation ID; retrying the same operation returns the original mount identities instead of applying the event again.

## Protocol summary

- `namespace create NAME`
- `namespace clone SOURCE NAME shared|private`
- `propagation NS PATH private|shared|slave [MASTER_GROUP]`
- `mount NS PATH FS_KEY OPERATION [ro] [private|shared:N|slave:N]`
- `freeze NS PATH`, `thaw NS PATH`
- `unmount NS PATH [local|propagate]`
- `open NS PATH`, `inspect-ref ID`, `close ID`
- `view NS`, `validate`
- `checkpoint PATH`, `reopen PATH`
- `failpoint on|off propagation.after_first|checkpoint.after_write`

`view` contains stable namespace paths, mount identities, backing keys, read-only flags, propagation roles, reference counts, and origins. Unmount removes a path from new lookup immediately. A detached mount with open references stays inspectable until the last reference closes. Checkpoints use an atomic temporary-file replacement and validate namespace ownership, tree structure, visible path uniqueness, propagation masters, and reference accounting before a reopened state becomes active.

## Temporary read-only freeze

`freeze NS PATH` forces the whole mount subtree at `PATH` to an effective read-only state, for example while a backup runs. It sets a temporary `frozen` overlay on every mount in the subtree and never touches the intrinsic read-only bit, so `thaw NS PATH` restores each mount exactly: mounts that were intrinsically read-only stay read-only, while writable mounts become writable again.

- Effective read-only is `read_only || frozen`; both `view` and `inspect-ref` report `ro=` (effective) and `frozen=`. Open references, including references to detached mounts, therefore observe the restriction, and the overlay survives checkpoint/reopen (checkpoint format version 3; versions 1 and 2 still load with no overlay).
- A new mount under an effectively read-only parent is rejected with a read-only error. A mount propagated into a restricted subtree from a writable peer inherits read-only on the restricted side, so a propagated copy can never become writable there, while the same group's copies in other namespaces keep their own state — freeze only walks the local namespace's tree.


## Performance workload

`tools/workload.rs` is a repeatable propagation workload with an independent correctness condition: after `N` source mounts, both peer views must have exactly `N + 1` visible entries. It can be compiled against the library without adding dependencies:

```sh
rustc --edition=2021 tools/workload.rs -L target/debug/deps --extern mountledger=target/debug/libmountledger.rlib -o target/workload
target/workload 2000
```

