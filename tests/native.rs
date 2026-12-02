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
fn propagation_failure_keeps_applied_targets_and_records_pending() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "failpoint on propagation.after_first");
    // Partial failure is now a successful manifest call: applied targets stay.
    let first = run(&mut ledger, "mount source /partial fs op-fail");
    let text = first.join("\n");
    assert!(first[0].starts_with("mounts="), "{first:?}");
    let applied: Vec<u64> = first[0]
        .split_whitespace()
        .next()
        .unwrap()
        .trim_start_matches("mounts=")
        .split(',')
        .map(|value| value.parse().unwrap())
        .collect();
    assert_eq!(applied.len(), 1, "only the source-side recipient applied first");
    assert!(text.contains("status=partial"), "{text}");
    assert!(text.contains(&format!("applied={}", applied[0])), "{text}");
    assert!(text.contains("pending=2"), "{text}");
    assert!(run(&mut ledger, "view source").join("\n").contains("partial"));
    assert!(!run(&mut ledger, "view peer").join("\n").contains("partial"));

    // Retrying the same operation after the fault clears fills only the pending peer.
    run(&mut ledger, "failpoint off propagation.after_first");
    let retry = run(&mut ledger, "mount source /partial fs op-fail");
    let retry_ids: Vec<u64> = retry[0]
        .split_whitespace()
        .next()
        .unwrap()
        .trim_start_matches("mounts=")
        .split(',')
        .map(|value| value.parse().unwrap())
        .collect();
    assert_eq!(retry_ids[0], applied[0], "successful instance identity is preserved");
    assert_eq!(retry_ids.len(), 2);
    let peer_view = run(&mut ledger, "view peer").join("\n");
    assert!(peer_view.contains("path=/partial"));
    assert!(peer_view.contains(&format!("origin={}", applied[0])));
}

#[test]
fn revoked_source_cancels_unfinished_propagation_event() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "failpoint on propagation.after_first");
    run(&mut ledger, "mount source /partial fs op-fail");
    let unmounted = run(&mut ledger, "unmount source /partial");
    assert!(unmounted.join("\n").contains("cancellation operation=op-fail"), "{unmounted:?}");
    let cancellations = run(&mut ledger, "cancellations").join("\n");
    assert!(cancellations.contains("operation=op-fail"));
    assert!(cancellations.contains("reason=source-revoked"));
    run(&mut ledger, "failpoint off propagation.after_first");
    let retry = run(&mut ledger, "mount source /partial fs op-fail").join("\n");
    assert!(retry.contains("status=cancelled"), "{retry}");
    assert!(!run(&mut ledger, "view peer").join("\n").contains("partial"));
    run(&mut ledger, "validate");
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

