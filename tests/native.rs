use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use mountledger::recovery;
use mountledger::Ledger;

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

#[test]
fn subtree_clone_becomes_standalone_root() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "mount source /srv volume op-srv");
    run(&mut ledger, "mount source /srv/conf settings op-conf");
    run(&mut ledger, "mount source /elsewhere other op-other");
    run(&mut ledger, "namespace clone source /srv app shared");

    let view = run(&mut ledger, "view app").join("\n");
    assert!(view.contains("path=/ mount="), "clone root must be the subtree copy");
    assert!(view.contains("path=/conf"), "subtree descendants are copied");
    assert!(!view.contains("path=/srv"), "the anchor's old path is not recreated");
    assert!(!view.contains("/elsewhere"), "siblings outside the subtree are not copied");
    assert!(!ledger.state.mounts.values().any(|mount| {
        mount.namespace == 2 && mount.parent.map(|parent| ledger.state.mounts[&parent].namespace != 2).unwrap_or(false)
    }), "no cloned mount may point at a source parent");
    assert!(ledger.execute("validate").is_ok());
}

#[test]
fn subtree_clone_preserves_read_only_and_internal_shared_group() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "mount source /srv volume op-srv");
    run(&mut ledger, "mount source /srv/conf settings op-conf ro");
    run(&mut ledger, "mount source /srv/data work op-data");
    run(&mut ledger, "namespace clone source /srv/conf app shared");

    let view = run(&mut ledger, "view app").join("\n");
    assert!(view.contains("path=/ mount="), "the copied anchor becomes the root");
    assert!(view.contains("ro=true"), "root keeps its read-only flag");
    assert!(!view.contains("path=/data"), "only the subtree is copied");
    assert!(ledger
        .execute("mount app /child fs op-child")
        .unwrap_err()
        .to_string()
        .contains("read-only"));
    assert!(ledger.execute("validate").is_ok());
}

fn shared_group_of(ledger: &Ledger, namespace: &str, path: &str) -> u64 {
    let ns = ledger
        .state
        .namespaces
        .values()
        .find(|namespace_entry| namespace_entry.name == namespace)
        .unwrap()
        .id;
    let mount = mountledger::tree::resolve(&ledger.state, ns, path).unwrap();
    match ledger.state.mounts[&mount].propagation {
        mountledger::Propagation::Shared(group) => group,
        other => panic!("expected shared, got {}", other.encode()),
    }
}

#[test]
fn subtree_clone_keeps_shared_group_internal_but_severed_from_source() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "mount source /srv volume op-srv");
    run(&mut ledger, "propagation source /srv shared");
    let group = shared_group_of(&ledger, "source", "/srv");
    // A second in-subtree member, plus one out-of-tree member of the same
    // group that must not come along with the clone.
    run(&mut ledger, &format!("mount source /srv/peer work op-peer shared:{group}"));
    run(&mut ledger, &format!("mount source /outside member op-out shared:{group}"));
    run(&mut ledger, "namespace clone source /srv app shared");

    let view = run(&mut ledger, "view app").join("\n");
    let cloned_root = shared_group_of(&ledger, "app", "/");
    let cloned_peer = shared_group_of(&ledger, "app", "/peer");
    assert_eq!(cloned_root, cloned_peer, "all cloned members join the same fresh group");
    assert_ne!(cloned_root, group, "the clone must not reuse the source's group");
    assert!(!view.contains(&format!("propagation=shared:{group}")),
        "the out-of-tree member is not copied");
    assert!(!view.contains("member"), "the out-of-tree member is not copied");

    // Propagation inside the clone still fans out to both cloned peers.
    let created = run(&mut ledger, &format!("mount app /new fs op-new shared:{cloned_root}"));
    let clone_view = run(&mut ledger, "view app").join("\n");
    assert!(clone_view.contains("path=/new"), "clone root receives the event");
    assert!(clone_view.contains("path=/peer/new"), "cloned peer receives the event");
    assert_eq!(created[0].matches(',').count() + 1, 2, "only the two clone members receive");
    // The source keeps propagating on its own original group, never into the clone.
    run(&mut ledger, "mount source /outside/z fs op-z");
    let source_view = run(&mut ledger, "view source").join("\n");
    assert!(source_view.contains("/srv/z"), "source group still works");
    assert!(!run(&mut ledger, "view app").join("\n").contains("/z"), "source event does not reach the clone");
    assert!(ledger.execute("validate").is_ok());
}

#[test]
fn subtree_clone_severs_source_propagation() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "mount source /tree volume op-tree");
    run(&mut ledger, "namespace clone source /tree app shared");
    let before = run(&mut ledger, "view app").join("\n");

    // Unmounting the same-named path in the source must not touch the clone.
    run(&mut ledger, "unmount source /tree propagate");
    assert_eq!(run(&mut ledger, "view app").join("\n"), before);
    // New mounts in the source must not appear in the clone either.
    run(&mut ledger, "mount source /later fs op-later");
    assert!(!run(&mut ledger, "view app").join("\n").contains("/later"));
}

#[test]
fn subtree_clone_capacity_failure_consumes_nothing() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "mount source /srv volume op-srv");
    run(&mut ledger, "mount source /srv/conf settings op-conf");
    let before = ledger.state.clone();
    // Leave fewer mount identifiers than the subtree needs.
    ledger.state.next_mount = u64::MAX - 1;
    let error = ledger
        .execute("namespace clone source /srv app shared")
        .unwrap_err();
    assert!(error.to_string().contains("capacity"), "expected capacity error, got {error}");
    assert_eq!(ledger.state.next_mount, u64::MAX - 1);
    assert_eq!(ledger.state.next_namespace, before.next_namespace);
    assert_eq!(ledger.state.next_peer, before.next_peer);
    assert!(!ledger.state.namespaces.values().any(|namespace| namespace.name == "app"));
    assert_eq!(
        ledger.state.mounts.values().filter(|mount| mount.origin.is_some()).count(),
        0,
        "no cloned mount may be left behind"
    );
}

#[test]
fn subtree_clone_checkpoint_roundtrip_validates() {
    let path = temp_file("subtree");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "mount source /srv volume op-srv");
    run(&mut ledger, "propagation source /srv shared");
    let group = shared_group_of(&ledger, "source", "/srv");
    run(&mut ledger, &format!("mount source /srv/data work op-data shared:{group}"));
    run(&mut ledger, "mount source /srv/locked secret op-locked ro");
    run(&mut ledger, "namespace clone source /srv app shared");
    run(&mut ledger, &format!("checkpoint {}", path.display()));
    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    assert!(reopened.execute("validate").is_ok());
    assert_eq!(run(&mut reopened, "view app"), run(&mut ledger, "view app"));
    let _ = fs::remove_file(path);
}

