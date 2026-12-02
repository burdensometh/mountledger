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
fn draining_namespace_keeps_old_refs_but_rejects_new_ones() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    let reference = run(&mut ledger, "open n /data")[0].split('=').nth(1).unwrap().to_string();
    let drain = run(&mut ledger, "namespace drain n");
    assert!(drain[0].contains("retired=false"), "drain must wait on the old reference: {}", drain[0]);
    // The path leaves new lookup immediately.
    assert!(ledger.execute("open n /data").unwrap_err().to_string().contains("draining"));
    // The old reference still reads the original mount and its old identity.
    let inspection = run(&mut ledger, &format!("inspect-ref {reference}"));
    assert!(inspection[0].contains("fs=volume"));
    assert!(inspection[0].contains("state=detached"));
    // The view exposes the lifecycle state and no visible data path.
    let view = run(&mut ledger, "view n").join("\n");
    assert!(view.contains("state=draining"));
    assert!(!view.contains("path=/data"));
    // Only after the last old reference closes does the namespace identity go away.
    let close = run(&mut ledger, &format!("close {reference}"));
    assert!(close[0].contains("reclaimed=true"));
    assert!(ledger.execute("view n").is_err());
}

#[test]
fn drained_name_is_reserved_until_last_ref_then_reused_with_new_identity() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data old op-old");
    let reference = run(&mut ledger, "open n /data")[0].split('=').nth(1).unwrap().to_string();
    run(&mut ledger, "namespace drain n");
    // A same-name replacement cannot steal the path while old refs are pending.
    assert!(ledger.execute("namespace create n").unwrap_err().to_string().contains("already exists"));
    run(&mut ledger, &format!("close {reference}"));
    let created = run(&mut ledger, "namespace create n");
    let new_id: u64 = created[0]
        .split_whitespace()
        .find_map(|part| part.strip_prefix("namespace="))
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(new_id, 1, "reused name must receive a fresh namespace identity");
    let view = run(&mut ledger, "view n").join("\n");
    assert!(view.contains("state=active"));
    assert!(!view.contains("path=/data"), "old subtree must not survive the new identity");
    // The new namespace mounts and opens normally under the reused name.
    run(&mut ledger, "mount n /data fresh op-fresh");
    let fresh_ref = run(&mut ledger, "open n /data")[0].split('=').nth(1).unwrap().to_string();
    assert!(run(&mut ledger, &format!("inspect-ref {fresh_ref}"))[0].contains("fs=fresh"));
}

#[test]
fn drain_blocks_shared_propagation_while_other_peers_keep_receiving() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer-a shared");
    run(&mut ledger, "namespace clone source peer-b shared");
    run(&mut ledger, "mount source /before fs-before op-before");
    assert!(run(&mut ledger, "view peer-a").join("\n").contains("/before"));
    run(&mut ledger, "open peer-a /before");
    run(&mut ledger, "namespace drain peer-a");
    // New fan-out skips the draining peer but still reaches every active peer.
    run(&mut ledger, "mount source /after fs-after op-after");
    assert!(!run(&mut ledger, "view peer-a").join("\n").contains("/after"));
    assert!(run(&mut ledger, "view peer-b").join("\n").contains("/after"));
    assert!(run(&mut ledger, "view source").join("\n").contains("/after"));
    // Local mount and propagation changes are refused on the draining peer.
    assert!(ledger.execute("mount peer-a /local fs-local op-local").unwrap_err().to_string().contains("draining"));
    assert!(ledger.execute("propagation peer-a / private").unwrap_err().to_string().contains("draining"));
    assert!(ledger.execute("namespace clone peer-a copy shared").unwrap_err().to_string().contains("draining"));
}

#[test]
fn drain_without_open_refs_retires_the_namespace_immediately() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    let drain = run(&mut ledger, "namespace drain n");
    assert!(drain[0].contains("retired=true"), "{}", drain[0]);
    assert!(ledger.execute("view n").is_err());
    // Every old mount identity was reclaimed, so the name is free right away.
    let created = run(&mut ledger, "namespace create n");
    assert!(created[0].starts_with("namespace="));
}

#[test]
fn draining_state_and_old_refs_survive_checkpoint_reopen() {
    let path = temp_file("drain");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    let reference = run(&mut ledger, "open n /data")[0].split('=').nth(1).unwrap().to_string();
    run(&mut ledger, "namespace drain n");
    run(&mut ledger, &format!("checkpoint {}", path.display()));
    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    // Reopen still waits on the same batch of old references.
    assert!(run(&mut reopened, &format!("inspect-ref {reference}"))[0].contains("state=detached"));
    assert!(reopened.execute("open n /data").unwrap_err().to_string().contains("draining"));
    assert!(reopened.execute("namespace create n").unwrap_err().to_string().contains("already exists"));
    let close = run(&mut reopened, &format!("close {reference}"));
    assert!(close[0].contains("reclaimed=true"));
    assert!(reopened.execute("view n").is_err());
    let created = run(&mut reopened, "namespace create n");
    assert!(created[0].starts_with("namespace="));
    let _ = fs::remove_file(path);
}

#[test]
fn multiple_old_refs_retire_namespace_only_after_the_final_close() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /a fs-a op-a");
    run(&mut ledger, "mount n /b fs-b op-b");
    let ref_a = run(&mut ledger, "open n /a")[0].split('=').nth(1).unwrap().to_string();
    let ref_b = run(&mut ledger, "open n /b")[0].split('=').nth(1).unwrap().to_string();
    run(&mut ledger, "namespace drain n");
    run(&mut ledger, &format!("close {ref_a}"));
    // One old reference remains, so the name must still be held.
    assert!(ledger.execute("namespace create n").unwrap_err().to_string().contains("already exists"));
    assert!(run(&mut ledger, &format!("inspect-ref {ref_b}"))[0].contains("fs=fs-b"));
    run(&mut ledger, &format!("close {ref_b}"));
    assert!(ledger.execute("view n").is_err());
    assert!(run(&mut ledger, "namespace create n")[0].starts_with("namespace="));
}

#[test]
fn validate_accepts_draining_namespace_while_refs_are_pending() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    run(&mut ledger, "open n /data");
    run(&mut ledger, "namespace drain n");
    run(&mut ledger, "validate");
}

