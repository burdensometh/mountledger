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
fn same_operation_id_in_two_namespaces_applies_independently() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create alpha");
    run(&mut ledger, "namespace create beta");
    // Both clients number their first request "op-1"; neither must be treated
    // as a retry of the other.
    let alpha = run(&mut ledger, "mount alpha /shared fs-a op-1");
    let beta = run(&mut ledger, "mount beta /shared fs-b op-1");
    assert_eq!(alpha, vec!["mounts=3".to_string()]);
    assert_eq!(beta, vec!["mounts=4".to_string()]);
    let alpha_view = run(&mut ledger, "view alpha").join("\n");
    let beta_view = run(&mut ledger, "view beta").join("\n");
    assert!(alpha_view.contains("path=/shared mount=3 fs=fs-a"));
    assert!(beta_view.contains("path=/shared mount=4 fs=fs-b"));
    // Each namespace's own retry still returns its own original result.
    assert_eq!(run(&mut ledger, "mount alpha /shared fs-a op-1"), alpha);
    assert_eq!(run(&mut ledger, "mount beta /shared fs-b op-1"), beta);
    let counts = (
        run(&mut ledger, "view alpha").iter().filter(|line| line.contains("path=/shared ")).count(),
        run(&mut ledger, "view beta").iter().filter(|line| line.contains("path=/shared ")).count(),
    );
    assert_eq!(counts, (1, 1));
}

#[test]
fn reused_operation_id_with_different_content_is_rejected() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    let original = run(&mut ledger, "mount n /data volume op-1");
    // Different fs key on the same operation number.
    let conflict = ledger.execute("mount n /data other-volume op-1").unwrap_err();
    assert!(conflict.to_string().contains("already committed"), "got {conflict}");
    // Different path, read-only flag and propagation role are each rejected.
    assert!(ledger.execute("mount n /else volume op-1").is_err());
    assert!(ledger.execute("mount n /data volume op-1 ro").is_err());
    assert!(ledger.execute("mount n /data volume op-1 shared:1").is_err());
    // The original mount is untouched, and an exact retry still returns it.
    assert_eq!(run(&mut ledger, "mount n /data volume op-1"), original);
    let view = run(&mut ledger, "view n").join("\n");
    assert!(view.contains("path=/data") && !view.contains("/else"));
}

#[test]
fn recreated_same_name_namespace_cannot_replay_old_operations() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create app");
    run(&mut ledger, "mount app /data volume op-1");
    assert!(run(&mut ledger, "view app").join("\n").contains("mount=2 fs=volume"));
    run(&mut ledger, "namespace delete app");
    // A fresh namespace reusing the name gets a fresh identity.
    let created = run(&mut ledger, "namespace create app");
    assert!(created[0].contains("namespace=2"), "{created:?}");
    // The old op-1 must not be recognized: the path is free and the mount is
    // applied rather than returning the deleted namespace's old mount id.
    let replayed = run(&mut ledger, "mount app /data volume op-1");
    assert_eq!(replayed, vec!["mounts=4".to_string()]);
    let view = run(&mut ledger, "view app").join("\n");
    assert!(view.contains("path=/data") && view.contains("mount=4 fs=volume"));
    // The old record still exists, scoped to the dead namespace id.
    assert!(ledger.state.operations.keys().any(|key| key.namespace == 1 && key.operation == "op-1"));
    // Deleting while references are open is refused.
    run(&mut ledger, "open app /data");
    let busy = ledger.execute("namespace delete app").unwrap_err();
    assert!(busy.to_string().contains("open references"), "got {busy}");
}

#[test]
fn checkpoint_roundtrip_keeps_operation_scope_across_restart() {
    let path = temp_file("scope");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create alpha");
    run(&mut ledger, "namespace create beta");
    run(&mut ledger, "mount alpha /x fs-a op-1");
    run(&mut ledger, "mount beta /x fs-b op-1");
    run(&mut ledger, &format!("checkpoint {}", path.display()));
    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    // Retries after restart return each namespace's own original mounts.
    assert_eq!(
        run(&mut reopened, "mount alpha /x fs-a op-1"),
        vec!["mounts=3".to_string()]
    );
    assert_eq!(
        run(&mut reopened, "mount beta /x fs-b op-1"),
        vec!["mounts=4".to_string()]
    );
    let conflict = reopened.execute("mount alpha /x fs-c op-1").unwrap_err();
    assert!(conflict.to_string().contains("already committed"));
    let _ = fs::remove_file(path);
}

#[test]
fn legacy_v2_checkpoint_still_reads_and_retries_by_rebound_namespace() {
    let path = temp_file("legacy-v2");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op-data");
    let opened = run(&mut ledger, "open n /data")[0].clone();
    let reference = opened.split('=').nth(1).unwrap().to_string();
    run(&mut ledger, "unmount n /data local");
    run(&mut ledger, &format!("checkpoint {}", path.display()));
    // Downgrade the v3 bytes into the historical v2 layout: old header version
    // and the two-field O record without request content.
    let encoded = fs::read_to_string(&path).unwrap();
    let mut legacy = String::new();
    for line in encoded.lines() {
        if line.starts_with("MOUNTLEDGER\t3\t") {
            legacy.push_str(&line.replacen("MOUNTLEDGER\t3\t", "MOUNTLEDGER\t2\t", 1));
        } else if let Some(rest) = line.strip_prefix("O\t") {
            let mut fields = rest.split('\t');
            let _namespace = fields.next().unwrap();
            let operation = fields.next().unwrap();
            let mounts = fields.next().unwrap();
            legacy.push_str(&format!("O\t{operation}\t{mounts}"));
        } else {
            legacy.push_str(line);
        }
        legacy.push('\n');
    }
    fs::write(&path, legacy).unwrap();
    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    // Detached reference confirmation from the old checkpoint is still readable.
    assert!(run(&mut reopened, &format!("inspect-ref {reference}"))[0].contains("state=detached"));
    // The rebound operation record keeps the retry idempotent.
    let retried = run(&mut reopened, "mount n /data volume op-data");
    assert!(retried[0].starts_with("mounts="));
    run(&mut reopened, &format!("close {reference}"));
    let _ = fs::remove_file(path);
}

#[test]
fn delete_and_recreate_then_checkpoint_keeps_old_confirmations_readable() {
    let path = temp_file("recreate");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create keeper");
    run(&mut ledger, "mount keeper /hold volume op-hold");
    let opened = run(&mut ledger, "open keeper /hold")[0].clone();
    let keep_ref = opened.split('=').nth(1).unwrap().to_string();
    run(&mut ledger, "unmount keeper /hold local");

    run(&mut ledger, "namespace create app");
    run(&mut ledger, "mount app /data volume op-1");
    run(&mut ledger, "namespace delete app");
    run(&mut ledger, "namespace create app");
    run(&mut ledger, "mount app /data volume op-1");
    run(&mut ledger, &format!("checkpoint {}", path.display()));

    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    // A detached confirmation captured before the restart is still readable.
    assert!(run(&mut reopened, &format!("inspect-ref {keep_ref}"))[0].contains("state=detached"));
    // The new incarnation's op-1 is its own record (fresh mount id), not the
    // deleted namespace's old one.
    assert_eq!(run(&mut reopened, "mount app /data volume op-1"), vec!["mounts=6".to_string()]);
    let conflict = reopened.execute("mount app /data other op-1").unwrap_err();
    assert!(conflict.to_string().contains("already committed"));
    run(&mut reopened, &format!("close {keep_ref}"));
    let _ = fs::remove_file(path);
}

