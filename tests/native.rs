use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use mountledger::recovery;
use mountledger::{Ledger, LedgerError};

fn run(ledger: &mut Ledger, command: &str) -> Vec<String> {
    ledger.execute(command).unwrap_or_else(|error| panic!("{command}: {error}")).lines
}

fn temp_file(name: &str) -> PathBuf {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    std::env::temp_dir().join(format!("mountledger-{name}-{nonce}.state"))
}

#[test]
fn shared_clone_receives_mount_while_private_clone_does_not() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "namespace clone source isolated private");
    let created = run(&mut ledger, "mount source /cache tmpfs op-1");
    assert!(created[0].contains(','), "mount must fan out to shared clone");
    let peer = run(&mut ledger, "view peer").join("\n");
    assert!(peer.contains("path=/cache"));
    let isolated = run(&mut ledger, "view isolated").join("\n");
    assert!(!isolated.contains("path=/cache"));
}

#[test]
fn slave_receives_master_event_without_backflow() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create master");
    let shared = run(&mut ledger, "propagation master / shared");
    let group = shared[0].split("shared:").nth(1).unwrap().parse::<u64>().unwrap();
    run(&mut ledger, "namespace create follower");
    run(&mut ledger, &format!("propagation follower / slave {group}"));
    run(&mut ledger, "mount master /from-master fs-a op-master");
    assert!(run(&mut ledger, "view follower").join("\n").contains("/from-master"));
    run(&mut ledger, "mount follower /local fs-b op-local");
    assert!(!run(&mut ledger, "view master").join("\n").contains("/local"));
}

#[test]
fn open_reference_survives_detach_and_last_close_reclaims() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    let opened = run(&mut ledger, "open n /data");
    let reference = opened[0].split('=').nth(1).unwrap().to_string();
    run(&mut ledger, "unmount n /data local");
    assert!(ledger.execute("view n").unwrap().lines.iter().all(|line| !line.contains("/data")));
    let inspection = run(&mut ledger, &format!("inspect-ref {reference}"));
    assert!(inspection[0].contains("state=detached"));
    let close = run(&mut ledger, &format!("close {reference}"));
    assert!(close[0].contains("reclaimed=true"));
}

#[test]
fn remount_does_not_confuse_old_reference_generation() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data old op-old");
    let reference = run(&mut ledger, "open n /data")[0].split('=').nth(1).unwrap().to_string();
    run(&mut ledger, "unmount n /data local");
    run(&mut ledger, "mount n /data new op-new");
    let inspection = run(&mut ledger, &format!("inspect-ref {reference}"));
    assert!(inspection[0].contains("fs=old"));
    assert!(run(&mut ledger, "view n").join("\n").contains("fs=new"));
}

#[test]
fn operation_retry_is_idempotent() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    let first = run(&mut ledger, "mount n /x fs op-same");
    let second = run(&mut ledger, "mount n /x fs op-same");
    assert_eq!(first, second);
    let paths = run(&mut ledger, "view n");
    assert_eq!(paths.iter().filter(|line| line.contains("path=/x ")).count(), 1);
}

#[test]
fn propagation_failure_rolls_back_all_targets() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "failpoint on propagation.after_first");
    assert!(ledger.execute("mount source /partial fs op-fail").is_err());
    assert!(!run(&mut ledger, "view source").join("\n").contains("partial"));
    assert!(!run(&mut ledger, "view peer").join("\n").contains("partial"));
}

#[test]
fn checkpoint_roundtrip_preserves_detached_reference_and_dedup() {
    let path = temp_file("roundtrip");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    let reference = run(&mut ledger, "open n /data")[0].split('=').nth(1).unwrap().to_string();
    run(&mut ledger, "unmount n /data local");
    run(&mut ledger, &format!("checkpoint {}", path.display()));
    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    assert!(run(&mut reopened, &format!("inspect-ref {reference}"))[0].contains("state=detached"));
    let retried = run(&mut reopened, "mount n /data volume op-data");
    assert!(retried[0].starts_with("mounts="));
    run(&mut reopened, &format!("close {reference}"));
    let _ = fs::remove_file(path);
}

#[test]
fn failed_checkpoint_keeps_previous_bytes() {
    let path = temp_file("atomic");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, &format!("checkpoint {}", path.display()));
    let before = fs::read(&path).unwrap();
    run(&mut ledger, "mount n /new fs op-new");
    run(&mut ledger, "failpoint on checkpoint.after_write");
    assert!(ledger.execute(&format!("checkpoint {}", path.display())).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    let _ = fs::remove_file(path);
}

#[test]
fn corrupted_owner_and_reference_counts_are_rejected() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /x fs op-x");
    run(&mut ledger, "open n /x");
    let encoded = recovery::encode(&ledger.state);
    let broken = encoded.replacen("\t2\t1\t1\tx\t", "\t2\t999\t1\tx\t", 1);
    assert!(recovery::decode(&broken).is_err());
    let broken_count = encoded.replacen("\tvisible\t1\t1\t", "\tvisible\t7\t1\t", 1);
    assert!(recovery::decode(&broken_count).is_err());
}

#[test]
fn readonly_parent_rejects_local_child() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /ro fs op-ro ro");
    let error = ledger.execute("mount n /ro/child fs op-child").unwrap_err();
    assert!(error.to_string().contains("read-only"));
}

fn group_of(ledger: &mut Ledger, namespace: &str) -> u64 {
    let line = ledger
        .execute(&format!("view {namespace}"))
        .expect("view succeeds")
        .lines
        .into_iter()
        .find(|line| line.starts_with("path=/ "))
        .expect("root view line");
    let token = line
        .split_whitespace()
        .find(|token| token.starts_with("propagation="))
        .expect("propagation token");
    token.rsplit(':').next().unwrap().parse().unwrap()
}

#[test]
fn events_propagate_through_multi_level_slave_chain() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create master");
    run(&mut ledger, "propagation master / shared");
    run(&mut ledger, "namespace create mid");
    run(&mut ledger, "namespace create leaf");
    let mid_group = {
        let out = run(&mut ledger, "propagation mid / slave 1");
        out[0].rsplit(':').next().unwrap().parse::<u64>().unwrap()
    };
    run(&mut ledger, &format!("propagation leaf / slave {mid_group}"));

    let created = run(&mut ledger, "mount master /top fs-top op-top");
    // One instance per namespace: master, mid, leaf.
    let ids: Vec<&str> = created[0].strip_prefix("mounts=").unwrap().split(',').collect();
    assert_eq!(ids.len(), 3, "event must reach every slave level once");
    assert!(run(&mut ledger, "view mid").join("\n").contains("path=/top"));
    assert!(run(&mut ledger, "view leaf").join("\n").contains("path=/top"));

    // Events at an intermediate slave travel downward, never back to master.
    run(&mut ledger, "mount mid /local fs-local op-local");
    assert!(run(&mut ledger, "view leaf").join("\n").contains("path=/local"));
    assert!(!run(&mut ledger, "view master").join("\n").contains("path=/local"));
}

#[test]
fn converging_slave_paths_create_one_instance_per_mount() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create root");
    run(&mut ledger, "propagation root / shared");
    run(&mut ledger, "namespace create left");
    run(&mut ledger, "namespace create right");
    run(&mut ledger, "namespace create join");
    let left_group = {
        let out = run(&mut ledger, "propagation left / slave 1");
        out[0].rsplit(':').next().unwrap().parse::<u64>().unwrap()
    };
    let right_group = {
        let out = run(&mut ledger, "propagation right / slave 1");
        out[0].rsplit(':').next().unwrap().parse::<u64>().unwrap()
    };
    run(&mut ledger, &format!("propagation join / slave {left_group}"));
    // join already has a group; re-enslaving keeps it and adds a second master.
    run(&mut ledger, &format!("propagation join / slave {right_group}"));

    let created = run(&mut ledger, "mount root /d fs-d op-d");
    let ids: Vec<&str> = created[0].strip_prefix("mounts=").unwrap().split(',').collect();
    assert_eq!(ids.len(), 4, "root, left, right and exactly one join instance");
    let join_view = run(&mut ledger, "view join").join("\n");
    assert_eq!(
        join_view.matches("path=/d ").count(),
        1,
        "converging paths must not duplicate the join instance"
    );
}

#[test]
fn cyclic_slave_relation_is_rejected_and_graph_is_untouched() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create master");
    run(&mut ledger, "propagation master / shared");
    run(&mut ledger, "namespace create mid");
    let mid_group = {
        let out = run(&mut ledger, "propagation mid / slave 1");
        out[0].rsplit(':').next().unwrap().parse::<u64>().unwrap()
    };
    run(&mut ledger, "namespace create leaf");
    run(&mut ledger, &format!("propagation leaf / slave {mid_group}"));
    let leaf_group = group_of(&mut ledger, "leaf");

    // Direct two-node cycle and a three-level back edge are both refused.
    let direct = ledger
        .execute(&format!("propagation master / slave {mid_group}"))
        .unwrap_err();
    assert!(matches!(direct, LedgerError::PropagationCycle { .. }));
    let deep = ledger
        .execute(&format!("propagation master / slave {leaf_group}"))
        .unwrap_err();
    assert!(matches!(deep, LedgerError::PropagationCycle { .. }));
    // A self-loop is a cycle too.
    let self_loop = ledger
        .execute("propagation master / slave 1")
        .unwrap_err();
    assert!(matches!(self_loop, LedgerError::PropagationCycle { .. }));

    // The existing graph is unchanged: master is still shared and events
    // still flow down the original chain exactly as before.
    assert!(
        run(&mut ledger, "view master")
            .join("\n")
            .contains("propagation=shared:1")
    );
    let created = run(&mut ledger, "mount master /kept fs op-kept");
    let ids: Vec<&str> = created[0].strip_prefix("mounts=").unwrap().split(',').collect();
    assert_eq!(ids.len(), 3);
    assert!(run(&mut ledger, "view leaf").join("\n").contains("path=/kept"));
}

#[test]
fn readonly_parent_yields_readonly_instances_for_writable_events() {
    use mountledger::model::{Mount, MountState, Namespace, Propagation, State};

    // Build a state whose source parent is writable while a downstream slave
    // parent is read-only, which the line protocol cannot construct directly.
    let mut state = State::default();
    let add_mount = |state: &mut State, id: u64, namespace: u64, parent: Option<u64>,
                     read_only: bool, propagation: Propagation| {
        state.mounts.insert(
            id,
            Mount {
                id,
                namespace,
                parent,
                name: if parent.is_none() { String::new() } else { "root-child".into() },
                fs_key: format!("fs-{id}"),
                read_only,
                propagation,
                state: MountState::Visible,
                refs: 0,
                generation: 1,
                origin: None,
            },
        );
    };
    state.namespaces.insert(
        1,
        Namespace { id: 1, name: "writable".into(), root: 1 },
    );
    state.namespaces.insert(
        2,
        Namespace { id: 2, name: "readonly-slave".into(), root: 2 },
    );
    add_mount(&mut state, 1, 1, None, false, Propagation::Shared(1));
    add_mount(&mut state, 2, 2, None, true, Propagation::Slave { group: 2, master: 1 });
    state.next_mount = 3;
    state.next_peer = 3;

    let mut ledger = Ledger { state };
    // A writable event at the writable source parent...
    let created = run(&mut ledger, "mount writable /child fs-child op-child");
    assert_eq!(created[0], "mounts=3,4");
    let view = run(&mut ledger, "view readonly-slave").join("\n");
    let line = view
        .lines()
        .find(|line| line.contains("path=/child"))
        .expect("propagated child");
    assert!(line.contains("ro=true"), "read-only parent forces a read-only instance: {line}");
    let source = run(&mut ledger, "view writable").join("\n");
    let source_line = source.lines().find(|line| line.contains("path=/child")).unwrap();
    assert!(source_line.contains("ro=false"));
}

#[test]
fn v3_checkpoint_preserves_slave_groups_and_legacy_checkpoints_upgrade() {
    let path = temp_file("multilevel");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create master");
    run(&mut ledger, "propagation master / shared");
    run(&mut ledger, "namespace create mid");
    let mid_group = {
        let out = run(&mut ledger, "propagation mid / slave 1");
        out[0].rsplit(':').next().unwrap().parse::<u64>().unwrap()
    };
    run(&mut ledger, "namespace create leaf");
    run(&mut ledger, &format!("propagation leaf / slave {mid_group}"));
    run(&mut ledger, "mount master /top fs op-top");
    run(&mut ledger, &format!("checkpoint {}", path.display()));

    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    // Chain survives the round trip and keeps propagating new events.
    run(&mut reopened, "mount master /later fs op-later");
    assert!(run(&mut reopened, "view leaf").join("\n").contains("path=/later"));

    // A faithful v2 checkpoint (shared master, direct slaves) reopens and its
    // slaves receive fresh owning groups so propagation keeps working.
    let v2_path = temp_file("legacy-v2");
    let v2 = [
        "MOUNTLEDGER\t2\t4\t4\t1\t2",
        "N\t1\tm\t1",
        "N\t2\ts\t2",
        "M\t1\t1\t-\t\tnamespace:m\t0\tshared:1\tvisible\t0\t1\t-\t/",
        "M\t2\t2\t-\t\tnamespace:s\t0\tslave:1\tvisible\t0\t1\t-\t/",
        "M\t3\t1\t1\tchild\tfs\t0\tprivate\tvisible\t0\t1\t-\t/child",
        "M\t4\t2\t2\tchild\tfs\t0\tprivate\tvisible\t0\t1\t3\t/child",
        "",
    ]
    .join("\n");
    fs::write(&v2_path, v2).unwrap();
    let mut legacy = Ledger::new();
    run(&mut legacy, &format!("reopen {}", v2_path.display()));
    run(&mut legacy, "mount m /post fs op-post");
    assert!(run(&mut legacy, "view s").join("\n").contains("path=/post"));
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(v2_path);
}

