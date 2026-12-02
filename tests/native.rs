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

fn line_for<'a>(lines: &'a [String], path: &str) -> &'a str {
    lines
        .iter()
        .find(|line| line.contains(&format!("path={path} ")))
        .unwrap_or_else(|| panic!("view must contain {path}"))
}

#[test]
fn freeze_makes_subtree_effectively_readonly_and_thaw_restores_each_bit() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    run(&mut ledger, "mount n /data/keepro special op-keepro ro");
    run(&mut ledger, "mount n /data/work scratch op-work");

    let affected = run(&mut ledger, "freeze n /data");
    assert_eq!(affected[0], "mounts=2,3,4", "freeze reports the whole subtree");

    let frozen = run(&mut ledger, "view n");
    let data = line_for(&frozen, "/data");
    let keepro = line_for(&frozen, "/data/keepro");
    let work = line_for(&frozen, "/data/work");
    assert!(data.contains("ro=true") && data.contains("frozen=true"));
    assert!(keepro.contains("ro=true") && keepro.contains("frozen=true"));
    assert!(work.contains("ro=true") && work.contains("frozen=true"));

    // New mounts cannot enter the frozen subtree.
    let error = ledger.execute("mount n /data/blocked fs op-blocked").unwrap_err();
    assert!(error.to_string().contains("read-only"));

    run(&mut ledger, "thaw n /data");
    let thawed = run(&mut ledger, "view n");
    let data = line_for(&thawed, "/data");
    let keepro = line_for(&thawed, "/data/keepro");
    let work = line_for(&thawed, "/data/work");
    // Writable mounts return to writable; the intrinsic ro mount stays ro.
    assert!(data.contains("ro=false") && data.contains("frozen=false"));
    assert!(keepro.contains("ro=true") && keepro.contains("frozen=false"));
    assert!(work.contains("ro=false") && work.contains("frozen=false"));

    // The subtree accepts writes again after thaw.
    run(&mut ledger, "mount n /data/again fs op-again");
}

#[test]
fn open_reference_sees_effective_readonly_through_freeze_and_detach_reopen() {
    let path = temp_file("freeze-ref");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    let reference = run(&mut ledger, "open n /data")[0].split('=').nth(1).unwrap().to_string();

    run(&mut ledger, "freeze n /data");
    let inspection = run(&mut ledger, &format!("inspect-ref {reference}"));
    assert!(inspection[0].contains("ro=true"));
    assert!(inspection[0].contains("frozen=true"));

    // Detach while frozen: the open reference still reports the restriction.
    run(&mut ledger, "unmount n /data local");
    let detached = run(&mut ledger, &format!("inspect-ref {reference}"));
    assert!(detached[0].contains("state=detached"));
    assert!(detached[0].contains("ro=true"));
    assert!(detached[0].contains("frozen=true"));

    run(&mut ledger, &format!("checkpoint {}", path.display()));
    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    let after_reopen = run(&mut reopened, &format!("inspect-ref {reference}"));
    assert!(after_reopen[0].contains("state=detached"));
    assert!(after_reopen[0].contains("ro=true"));
    assert!(after_reopen[0].contains("frozen=true"));

    run(&mut reopened, &format!("close {reference}"));
    let _ = fs::remove_file(path);
}

#[test]
fn freeze_is_local_and_propagated_copies_never_become_writable() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "mount source /data volume op-data shared:1");

    // Freeze only the receiving-side subtree; the source copy stays writable.
    run(&mut ledger, "freeze peer /data");
    let source_view = run(&mut ledger, "view source");
    let peer_view = run(&mut ledger, "view peer");
    assert!(line_for(&source_view, "/data").contains("ro=false"));
    let peer_data = line_for(&peer_view, "/data");
    assert!(peer_data.contains("ro=true"));
    assert!(peer_data.contains("frozen=true"));

    // A local mount under the frozen subtree is rejected and rolls back, so
    // neither side gains an entry.
    let error = ledger.execute("mount peer /data/blocked fs op-blocked").unwrap_err();
    assert!(error.to_string().contains("read-only"));
    let peer_view = run(&mut ledger, "view peer");
    assert!(!peer_view.join("\n").contains("/data/blocked"));

    // A mount propagated from the writable source inherits read-only on the
    // restricted side; the source-side copy stays writable.
    run(&mut ledger, "mount source /data/incoming fs op-in shared:1");
    let source_view = run(&mut ledger, "view source");
    let peer_view = run(&mut ledger, "view peer");
    assert!(line_for(&source_view, "/data/incoming").contains("ro=false"));
    assert!(line_for(&peer_view, "/data/incoming").contains("ro=true"));

    // After thaw the restricted-side copy remains read-only (its own bit),
    // while the source copy is still independently writable.
    run(&mut ledger, "thaw peer /data");
    let source_view = run(&mut ledger, "view source");
    let peer_view = run(&mut ledger, "view peer");
    assert!(line_for(&source_view, "/data/incoming").contains("ro=false"));
    assert!(line_for(&peer_view, "/data/incoming").contains("ro=true"));
    assert!(line_for(&peer_view, "/data").contains("ro=false"));
}

#[test]
fn frozen_namespace_clone_and_thaw_keep_independent_states() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    run(&mut ledger, "freeze n /data");
    run(&mut ledger, "namespace clone n copy shared");
    let copy_view = run(&mut ledger, "view copy");
    assert!(line_for(&copy_view, "/data").contains("frozen=true"));
    assert!(line_for(&copy_view, "/data").contains("ro=true"));

    // Thawing one namespace's tree does not touch the independent clone.
    run(&mut ledger, "thaw n /data");
    let original = run(&mut ledger, "view n");
    let copy = run(&mut ledger, "view copy");
    assert!(line_for(&original, "/data").contains("frozen=false"));
    assert!(line_for(&copy, "/data").contains("frozen=true"));
}

#[test]
fn legacy_v2_checkpoint_decodes_without_frozen_overlay() {
    // Hand-built version 2 checkpoint: one namespace root and one child mount.
    let v2 = [
        "MOUNTLEDGER\t2\t2\t3\t1\t1",
        "N\t1\tapp\t1",
        "M\t1\t1\t-\t\tnamespace:app\t0\tprivate\tvisible\t0\t1\t-\t/",
        "M\t2\t1\t1\tdata\tvolume\t1\tprivate\tvisible\t0\t1\t-\t/data",
        "",
    ]
    .join("\n");
    let state = recovery::decode(&v2).expect("v2 checkpoint must still load");
    assert_eq!(state.mounts[&2].read_only, true);
    assert_eq!(state.mounts[&2].frozen, false);
    assert!(state.mounts[&2].effective_read_only());
}

