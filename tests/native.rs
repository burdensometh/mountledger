use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use mountledger::propagation;
use mountledger::recovery;
use mountledger::Ledger;
use mountledger::MountId;

fn run(ledger: &mut Ledger, command: &str) -> Vec<String> {
    ledger
        .execute(command)
        .unwrap_or_else(|error| panic!("{command}: {error}"))
        .lines
}

fn temp_file(name: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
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
    assert!(
        created[0].contains(','),
        "mount must fan out to shared clone"
    );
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
    let group = shared[0]
        .split("shared:")
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap();
    run(&mut ledger, "namespace create follower");
    run(
        &mut ledger,
        &format!("propagation follower / slave {group}"),
    );
    run(&mut ledger, "mount master /from-master fs-a op-master");
    assert!(run(&mut ledger, "view follower")
        .join("\n")
        .contains("/from-master"));
    run(&mut ledger, "mount follower /local fs-b op-local");
    assert!(!run(&mut ledger, "view master")
        .join("\n")
        .contains("/local"));
}

#[test]
fn open_reference_survives_detach_and_last_close_reclaims() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    let opened = run(&mut ledger, "open n /data");
    let reference = opened[0].split('=').nth(1).unwrap().to_string();
    run(&mut ledger, "unmount n /data local");
    assert!(ledger
        .execute("view n")
        .unwrap()
        .lines
        .iter()
        .all(|line| !line.contains("/data")));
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
    let reference = run(&mut ledger, "open n /data")[0]
        .split('=')
        .nth(1)
        .unwrap()
        .to_string();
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
    assert_eq!(
        paths
            .iter()
            .filter(|line| line.contains("path=/x "))
            .count(),
        1
    );
}

#[test]
fn propagation_failure_rolls_back_all_targets() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "failpoint on propagation.after_first");
    assert!(ledger.execute("mount source /partial fs op-fail").is_err());
    assert!(!run(&mut ledger, "view source")
        .join("\n")
        .contains("partial"));
    assert!(!run(&mut ledger, "view peer").join("\n").contains("partial"));
}

#[test]
fn checkpoint_roundtrip_preserves_detached_reference_and_dedup() {
    let path = temp_file("roundtrip");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    let reference = run(&mut ledger, "open n /data")[0]
        .split('=')
        .nth(1)
        .unwrap()
        .to_string();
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
    assert!(ledger
        .execute(&format!("checkpoint {}", path.display()))
        .is_err());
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

fn assert_indexed_matches_reference(ledger: &mut Ledger, label: &str) {
    let ids: Vec<MountId> = ledger.state.mounts.keys().copied().collect();
    for parent in ids {
        let indexed = propagation::resolve_receivers(&mut ledger.state, parent).unwrap();
        let reference = propagation::reference_receivers(&ledger.state, parent).unwrap();
        assert_eq!(
            indexed.iter().copied().collect::<BTreeSet<_>>(),
            reference.iter().copied().collect::<BTreeSet<_>>(),
            "{label}: receiver sets diverge for parent {parent}"
        );
    }
}

#[test]
fn peer_and_slave_each_receive_one_event() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    let shared = run(&mut ledger, "propagation source / shared");
    let group = shared[0]
        .split("shared:")
        .nth(1)
        .unwrap()
        .parse::<u64>()
        .unwrap();
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "namespace create follower");
    run(
        &mut ledger,
        &format!("propagation follower / slave {group}"),
    );

    let created = run(&mut ledger, "mount source /data tmpfs op-data");
    let mounts: Vec<&str> = created[0]
        .strip_prefix("mounts=")
        .unwrap()
        .split(',')
        .collect();
    // Source, shared peer and slave each receive exactly one mount instance.
    assert_eq!(mounts.len(), 3);
    assert_eq!(mounts.iter().collect::<BTreeSet<_>>().len(), 3);

    for namespace in ["source", "peer", "follower"] {
        let view = run(&mut ledger, &format!("view {namespace}")).join("\n");
        assert!(
            view.contains("path=/data "),
            "{namespace} must receive /data"
        );
        assert_eq!(
            view.lines()
                .filter(|line| line.contains("path=/data "))
                .count(),
            1,
            "{namespace} must receive exactly one /data"
        );
    }
    assert_indexed_matches_reference(&mut ledger, "peer-and-slave");
}

#[test]
fn private_or_removed_receiver_gets_no_further_events() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    // Shared non-root receiver parent, created before the shared clone so the
    // clone owns a peer copy of it.
    run(&mut ledger, "mount source /rx fs-rx op-rx shared:1");
    run(&mut ledger, "namespace clone source peer shared");
    let group = run(&mut ledger, "propagation source /rx shared")[0]
        .split("shared:")
        .nth(1)
        .unwrap()
        .to_string();

    run(&mut ledger, "mount source /rx/event fs-e1 op-e1");
    assert!(run(&mut ledger, "view peer")
        .join("\n")
        .contains("path=/rx/event"));

    // A slave of the shared group joins the same propagation domain.
    run(&mut ledger, "namespace create follower");
    run(
        &mut ledger,
        &format!("propagation follower / slave {group}"),
    );
    run(&mut ledger, "mount source /rx/again fs-e2 op-e2");
    assert!(run(&mut ledger, "view follower")
        .join("\n")
        .contains("path=/again"));

    // The shared peer receiver goes private; the slave root leaves the master
    // group. Neither may receive the next event.
    run(&mut ledger, "propagation peer /rx private");
    run(&mut ledger, "propagation follower / private");

    run(&mut ledger, "mount source /rx/third fs-e3 op-e3");
    assert!(!run(&mut ledger, "view peer")
        .join("\n")
        .contains("path=/third"));
    assert!(!run(&mut ledger, "view follower")
        .join("\n")
        .contains("path=/third"));
    // The source still receives its own event exactly once.
    assert_eq!(
        run(&mut ledger, "view source")
            .iter()
            .filter(|line| line.contains("path=/rx/third "))
            .count(),
        1
    );
    assert_indexed_matches_reference(&mut ledger, "private-or-removed");
}

#[test]
fn detached_receiver_mount_is_removed_from_propagation() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "mount source /rx fs-rx op-rx shared:1");
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "mount source /rx/event fs-e1 op-e1");
    assert!(run(&mut ledger, "view peer")
        .join("\n")
        .contains("path=/rx/event"));

    let peer_namespace = ledger
        .state
        .namespaces
        .values()
        .find(|namespace| namespace.name == "peer")
        .unwrap()
        .id;
    let peer_rx = ledger
        .state
        .mounts
        .values()
        .find(|mount| mount.namespace == peer_namespace && mount.name == "rx")
        .unwrap()
        .id;
    run(&mut ledger, "unmount peer /rx/event local");
    run(&mut ledger, "unmount peer /rx local");
    // An unreferenced detached mount is reclaimed immediately, which also
    // removes it from every derived propagation index.
    assert!(!ledger.state.mounts.contains_key(&peer_rx));
    assert!(ledger
        .state
        .peer_members
        .values()
        .all(|members| !members.contains(&peer_rx)));
    assert!(ledger
        .state
        .slave_members
        .values()
        .all(|members| !members.contains(&peer_rx)));

    // The removed peer receiver is gone from the indexes: the next event only
    // reaches the source side.
    let created = run(&mut ledger, "mount source /rx/next fs-next op-next");
    assert_eq!(
        created[0]
            .strip_prefix("mounts=")
            .unwrap()
            .split(',')
            .count(),
        1
    );
    assert!(!run(&mut ledger, "view peer")
        .join("\n")
        .contains("path=/next"));
    assert_indexed_matches_reference(&mut ledger, "detached-receiver");
}

#[test]
fn reopened_receiver_sets_match_full_table_reference() {
    let path = temp_file("receivers");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    let group = run(&mut ledger, "propagation source / shared")[0]
        .split("shared:")
        .nth(1)
        .unwrap()
        .to_string();
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "namespace create follower");
    run(
        &mut ledger,
        &format!("propagation follower / slave {group}"),
    );
    run(&mut ledger, "namespace create bystander");
    run(&mut ledger, "propagation bystander / shared");
    run(&mut ledger, "mount source /a fs-a op-a");
    run(&mut ledger, "mount source /b fs-b op-b");
    run(&mut ledger, "unmount follower /a local");
    run(&mut ledger, "propagation peer / private");
    run(&mut ledger, "propagation follower / private");
    assert_indexed_matches_reference(&mut ledger, "before-checkpoint");

    run(&mut ledger, &format!("checkpoint {}", path.display()));
    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));

    let ids: Vec<MountId> = reopened.state.mounts.keys().copied().collect();
    for parent in ids {
        let indexed = propagation::resolve_receivers(&mut reopened.state, parent).unwrap();
        let reference = propagation::reference_receivers(&reopened.state, parent).unwrap();
        assert_eq!(
            indexed.iter().copied().collect::<BTreeSet<_>>(),
            reference.iter().copied().collect::<BTreeSet<_>>(),
            "reopened receiver sets diverge for parent {parent}"
        );
    }
    // Post-recovery events follow exactly the reference semantics: the peer
    // left the group (private) and the slave root left its master group, so
    // only the source root still receives propagated events.
    let created = run(&mut reopened, "mount source /c fs-c op-c");
    assert_eq!(
        created[0]
            .strip_prefix("mounts=")
            .unwrap()
            .split(',')
            .count(),
        1
    );
    assert!(!run(&mut reopened, "view peer")
        .join("\n")
        .contains("path=/c"));
    assert!(!run(&mut reopened, "view follower")
        .join("\n")
        .contains("path=/c"));
    let _ = fs::remove_file(path);
}

#[test]
fn rollback_restores_derived_indexes() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "failpoint on propagation.after_first");
    assert!(ledger.execute("mount source /partial fs op-fail").is_err());
    run(&mut ledger, "failpoint off propagation.after_first");
    // The rolled-back state must keep indexes identical to a full-table scan,
    // and a subsequent event still fans out to both peers.
    assert_indexed_matches_reference(&mut ledger, "after-rollback");
    let created = run(&mut ledger, "mount source /ok fs-op-ok op-ok");
    assert_eq!(
        created[0]
            .strip_prefix("mounts=")
            .unwrap()
            .split(',')
            .count(),
        2
    );
    assert!(run(&mut ledger, "view peer")
        .join("\n")
        .contains("path=/ok"));
}

#[test]
fn unrelated_groups_are_skipped_by_indexed_resolution() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create tracked");
    run(&mut ledger, "propagation tracked / shared");
    run(&mut ledger, "namespace clone tracked twin shared");
    for index in 0..25usize {
        run(&mut ledger, &format!("namespace create other-{index}"));
        run(&mut ledger, &format!("propagation other-{index} / shared"));
    }
    let before = ledger.state.propagation_inspections;
    run(&mut ledger, "mount tracked /solo fs-solo op-solo");
    let inspections = ledger.state.propagation_inspections - before;
    // The source mount itself plus the two members of its peer group: the 25
    // unrelated groups are never inspected.
    assert_eq!(inspections, 3);
    let twin = run(&mut ledger, "view twin").join("\n");
    assert!(twin.contains("path=/solo"));
    let other = run(&mut ledger, "view other-0").join("\n");
    assert!(!other.contains("path=/solo"));
    assert_indexed_matches_reference(&mut ledger, "unrelated-groups");
}
