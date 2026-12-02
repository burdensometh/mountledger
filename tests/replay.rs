//! Behavioral coverage for replayable propagation events:
//! partial application manifests, operation-ID resume, and source-revocation
//! cancellation records (including checkpoint restart).

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use mountledger::model::EventStatus;
use mountledger::recovery;
use mountledger::Ledger;

fn run(ledger: &mut Ledger, command: &str) -> Vec<String> {
    ledger
        .execute(command)
        .unwrap_or_else(|error| panic!("{command}: {error}"))
        .lines
}

fn run_text(ledger: &mut Ledger, command: &str) -> String {
    run(ledger, command).join("\n")
}

fn temp_file(name: &str) -> PathBuf {
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    std::env::temp_dir().join(format!("mountledger-replay-{name}-{nonce}.state"))
}

fn csv_ids(line: &str) -> Vec<u64> {
    let first_token = line.split_whitespace().next().unwrap_or("");
    let value = first_token.trim_start_matches("mounts=");
    if value.is_empty() {
        return Vec::new();
    }
    value.split(',').map(|part| part.parse().unwrap()).collect()
}

fn bare_value(lines: &[String], key: &str) -> String {
    let prefix = format!("{key}=");
    lines
        .iter()
        .find_map(|line| line.trim().strip_prefix(&prefix).map(str::to_string))
        .unwrap_or_else(|| panic!("missing line with {key}= in {lines:?}"))
}

fn view_mount_id(view_line: &str) -> u64 {
    view_line
        .split_whitespace()
        .find_map(|token| token.strip_prefix("mount=")?.parse::<u64>().ok())
        .expect("view line carries mount id")
}

fn root_mount_id(ledger: &mut Ledger, namespace: &str) -> u64 {
    let view = run(ledger, &format!("view {namespace}"));
    let root_line = view
        .iter()
        .find(|line| line.starts_with("path=/ "))
        .unwrap_or_else(|| panic!("{namespace} has root view line: {view:?}"));
    view_mount_id(root_line)
}

fn setup_source_with_peer() -> (Ledger, u64) {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer shared");
    let peer_root = root_mount_id(&mut ledger, "peer");
    (ledger, peer_root)
}

#[test]
fn partial_failure_returns_explicit_applied_and_pending_manifest() {
    let (mut ledger, peer_root) = setup_source_with_peer();
    run(&mut ledger, "failpoint on propagation.after_first");

    let first = run(&mut ledger, "mount source /partial fs-op op-fail");
    let text = first.join("\n");

    // The call succeeds and leads with the applied identity list.
    assert!(first[0].starts_with("mounts="), "first line: {first:?}");
    let applied = csv_ids(&first[0]);
    // Fixture ids: source root 1, shared peer root 2, then the source child is 3.
    assert_eq!(applied, vec![3]);
    let source_child = applied[0];

    // Explicit applied/pending manifest.
    assert!(text.contains("status=partial"), "manifest: {text}");
    assert!(text.contains(&format!("applied={source_child}")), "manifest: {text}");
    assert!(text.contains(&format!("pending={peer_root}")), "manifest: {text}");
    assert_eq!(bare_value(&first, "pending"), peer_root.to_string());

    // Successful target stays visible; the failed recipient has no replica yet.
    let source_view = run_text(&mut ledger, "view source");
    assert!(source_view.contains(&format!("path=/partial mount={source_child}")));
    let peer_view = run_text(&mut ledger, "view peer");
    assert!(!peer_view.contains("/partial"));

    // The failure is recorded as a durable replayable event.
    let event = ledger
        .state
        .events
        .get("op-fail")
        .expect("replayable event recorded");
    assert_eq!(event.status(), EventStatus::Open);
    assert_eq!(event.applied_mounts(), vec![source_child]);
    assert_eq!(event.pending_targets(), vec![peer_root]);
    assert_eq!(event.deliveries.len(), 2);
    assert_eq!(ledger.state.next_mount, source_child + 1);
}

#[test]
fn retry_same_operation_fills_only_pending_and_keeps_successful_instances() {
    let (mut ledger, peer_root) = setup_source_with_peer();
    run(&mut ledger, "failpoint on propagation.after_first");
    let first = run(&mut ledger, "mount source /partial fs-op op-fail");
    let source_id = csv_ids(&first[0])[0];
    assert_eq!(bare_value(&first, "pending"), peer_root.to_string());

    // The transient fault clears; retrying the same operation resumes the event.
    run(&mut ledger, "failpoint off propagation.after_first");
    let retry = run(&mut ledger, "mount source /partial fs-op op-fail");
    let retry_text = retry.join("\n");
    assert!(retry_text.contains("status=complete"), "retry manifest: {retry_text}");
    let ids = csv_ids(&retry[0]);
    assert_eq!(ids.len(), 2, "cumulative applied identities: {retry:?}");
    assert_eq!(ids[0], source_id, "successful source instance must not be rebuilt");
    let peer_id = ids[1];
    assert_ne!(peer_id, source_id);

    // Source view still names the original mount identity, exactly one /partial entry.
    let source_view = run(&mut ledger, "view source");
    let partial_lines: Vec<_> = source_view.iter().filter(|l| l.contains("path=/partial ")).collect();
    assert_eq!(partial_lines.len(), 1);
    assert_eq!(view_mount_id(partial_lines[0]), source_id);

    // Pending target now has its replica, traced to the original source instance.
    let peer_view = run(&mut ledger, "view peer");
    let peer_partial: Vec<_> = peer_view.iter().filter(|l| l.contains("path=/partial ")).collect();
    assert_eq!(peer_partial.len(), 1);
    let line = peer_partial[0];
    assert_eq!(view_mount_id(line), peer_id);
    assert!(line.contains(&format!("origin={source_id}")), "origin chain: {line}");

    // A further identical retry is a pure no-op replay: same identities, no new ids.
    let next_before = ledger.state.next_mount;
    let again = run(&mut ledger, "mount source /partial fs-op op-fail");
    assert_eq!(csv_ids(&again[0]), vec![source_id, peer_id]);
    assert_eq!(ledger.state.next_mount, next_before);
    let event = ledger.state.events.get("op-fail").unwrap();
    assert_eq!(event.status(), EventStatus::Complete);
    assert_eq!(event.applied_mounts(), vec![source_id, peer_id]);
    assert!(event.pending_targets().is_empty());
}

#[test]
fn revoked_source_converts_pending_event_to_cancellation_record() {
    let (mut ledger, peer_root) = setup_source_with_peer();
    run(&mut ledger, "failpoint on propagation.after_first");
    let first = run(&mut ledger, "mount source /doomed fs-d op-doom");
    let source_id = csv_ids(&first[0])[0];
    assert_eq!(bare_value(&first, "pending"), peer_root.to_string());

    // Revoking the source mount (default propagate unmount) terminalises the pending delivery.
    let unmount_out = run(&mut ledger, "unmount source /doomed");
    let unmount_text = unmount_out.join("\n");
    assert!(
        unmount_text.contains("cancellation operation=op-doom reason=source-revoked"),
        "unmount output: {unmount_text}"
    );
    assert!(unmount_text.contains(&format!("targets={peer_root}")), "{unmount_text}");

    let cancellations = run_text(&mut ledger, "cancellations");
    assert!(
        cancellations.contains(&format!(
            "cancellation operation=op-doom target={peer_root} reason=source-revoked"
        )),
        "cancellation log: {cancellations}"
    );
    let event_text = run_text(&mut ledger, "events op-doom");
    assert!(event_text.contains("status=cancelled"), "{event_text}");
    assert!(
        event_text.contains(&format!("state=cancelled mount=- note=source-revoked")),
        "{event_text}"
    );

    // Retrying with the same operation after the fault clears must not recreate the recipient.
    run(&mut ledger, "failpoint off propagation.after_first");
    let retry = run_text(&mut ledger, "mount source /doomed fs-d op-doom");
    assert!(retry.contains("status=cancelled"), "retry after cancel: {retry}");
    assert!(retry.contains(&format!("cancelled={peer_root}")), "{retry}");

    // Every view stays explainable: neither namespace shows the revoked path.
    assert!(!run_text(&mut ledger, "view peer").contains("/doomed"));
    assert!(!run_text(&mut ledger, "view source").contains("/doomed"));
    run(&mut ledger, "validate");

    let event = ledger.state.events.get("op-doom").unwrap();
    assert_eq!(event.status(), EventStatus::Cancelled);
    assert_eq!(event.cancelled_targets(), vec![peer_root]);
    assert!(event.pending_targets().is_empty());
    // The applied source identity remains historical record even though its mount was reclaimed.
    assert_eq!(event.applied_mounts(), vec![source_id]);
    assert!(recovery::validate(&ledger.state).is_ok());
}

#[test]
fn local_source_unmount_likewise_cancels_pending_delivery() {
    let (mut ledger, peer_root) = setup_source_with_peer();
    run(&mut ledger, "failpoint on propagation.after_first");
    run(&mut ledger, "mount source /doomed-local fs-d op-local");
    let out = run(&mut ledger, "unmount source /doomed-local local");
    let text = out.join("\n");
    assert!(text.contains("cancellation operation=op-local"), "{text}");
    assert!(text.contains(&format!("targets={peer_root}")), "{text}");
    assert!(run_text(&mut ledger, "cancellations").contains("operation=op-local"));
}

#[test]
fn cancellation_records_survive_checkpoint_and_reopen() {
    let path = temp_file("cancel-persist");
    let (mut ledger, peer_root) = setup_source_with_peer();
    run(&mut ledger, "failpoint on propagation.after_first");
    run(&mut ledger, "mount source /gone fs-g op-gone");
    run(&mut ledger, "unmount source /gone");
    run(&mut ledger, &format!("checkpoint {}", path.display()));

    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    let cancellations = run_text(&mut reopened, "cancellations");
    assert!(
        cancellations.contains(&format!(
            "cancellation operation=op-gone target={peer_root} reason=source-revoked"
        )),
        "restored cancellations: {cancellations}"
    );
    run(&mut reopened, "validate");

    let retry = run_text(&mut reopened, "mount source /gone fs-g op-gone");
    assert!(retry.contains("status=cancelled"), "post-reopen retry: {retry}");
    assert!(!run_text(&mut reopened, "view peer").contains("/gone"));
    let _ = fs::remove_file(&path);
}

#[test]
fn pending_event_resumes_after_checkpoint_reopen() {
    let path = temp_file("pending-resume");
    let (mut ledger, _peer_root) = setup_source_with_peer();
    run(&mut ledger, "failpoint on propagation.after_first");
    run(&mut ledger, "mount source /queued fs-q op-q");
    run(&mut ledger, &format!("checkpoint {}", path.display()));

    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    let pending = run_text(&mut reopened, "pending");
    assert!(pending.contains("operation=op-q"), "restored queue: {pending}");

    let retry = run(&mut reopened, "mount source /queued fs-q op-q");
    let text = retry.join("\n");
    assert!(text.contains("status=complete"), "resumed after reopen: {text}");
    assert_eq!(csv_ids(&retry[0]).len(), 2);
    assert!(run_text(&mut reopened, "view peer").contains("path=/queued"));
    run(&mut reopened, "validate");
    let _ = fs::remove_file(&path);
}

#[test]
fn fan_out_to_three_namespaces_records_failed_and_unattempted_tail() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer1 shared");
    run(&mut ledger, "namespace clone source peer2 shared");
    let peer1_root = root_mount_id(&mut ledger, "peer1");
    let peer2_root = root_mount_id(&mut ledger, "peer2");

    run(&mut ledger, "failpoint on propagation.after_first");
    let first = run(&mut ledger, "mount source /fan fs-f op-fan");
    let source_id = csv_ids(&first[0])[0];
    let pending = bare_value(&first, "pending");
    let pending_ids: Vec<u64> = pending.split(',').map(|p| p.parse().unwrap()).collect();
    assert_eq!(pending_ids, vec![peer1_root, peer2_root]);

    assert!(run_text(&mut ledger, "view source").contains(&format!("path=/fan mount={source_id}")));
    assert!(!run_text(&mut ledger, "view peer1").contains("/fan"));
    assert!(!run_text(&mut ledger, "view peer2").contains("/fan"));

    run(&mut ledger, "failpoint off propagation.after_first");
    let retry = run(&mut ledger, "mount source /fan fs-f op-fan");
    let ids = csv_ids(&retry[0]);
    // First call allocated only the source child (`source_id`); the two tail
    // recipients get the next two ids on resume, in stable fan-out order.
    assert_eq!(ids, vec![source_id, source_id + 1, source_id + 2]);
    assert_eq!(ids.len(), 3);

    let peer1_view = run(&mut ledger, "view peer1");
    let peer1_fan = peer1_view.iter().find(|l| l.contains("path=/fan ")).unwrap();
    let peer1_id = view_mount_id(peer1_fan);
    assert!(peer1_fan.contains(&format!("origin={source_id}")));
    let peer2_view = run(&mut ledger, "view peer2");
    let peer2_fan = peer2_view.iter().find(|l| l.contains("path=/fan ")).unwrap();
    let peer2_id = view_mount_id(peer2_fan);
    assert!(peer2_fan.contains(&format!("origin={source_id}")));
    assert_ne!(peer1_id, source_id);
    assert_ne!(peer2_id, source_id);
    assert_ne!(peer1_id, peer2_id);

    let event = ledger.state.events.get("op-fan").unwrap();
    assert_eq!(event.applied_mounts(), ids);
    run(&mut ledger, "validate");
}

#[test]
fn replay_command_drives_a_pending_event() {
    let (mut ledger, _peer_root) = setup_source_with_peer();
    run(&mut ledger, "failpoint on propagation.after_first");
    run(&mut ledger, "mount source /via-replay fs-r op-replay");
    run(&mut ledger, "failpoint off propagation.after_first");
    let out = run_text(&mut ledger, "replay op-replay");
    assert!(out.contains("status=complete"), "replay output: {out}");
    assert!(run_text(&mut ledger, "view peer").contains("path=/via-replay"));
}

#[test]
fn bare_replay_drives_every_open_event() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "propagation source / shared");
    run(&mut ledger, "namespace clone source peer shared");
    run(&mut ledger, "failpoint on propagation.after_first");
    run(&mut ledger, "mount source /a fs-a op-a");
    run(&mut ledger, "mount source /b fs-b op-b");
    assert_eq!(run(&mut ledger, "pending").len(), 2);
    run(&mut ledger, "failpoint off propagation.after_first");
    let out = run_text(&mut ledger, "replay");
    assert!(out.contains("operation=op-a status=complete"), "{out}");
    assert!(out.contains("operation=op-b status=complete"), "{out}");
    let peer = run_text(&mut ledger, "view peer");
    assert!(peer.contains("path=/a"));
    assert!(peer.contains("path=/b"));
    assert!(run(&mut ledger, "pending").is_empty());
    run(&mut ledger, "validate");
}

#[test]
fn fully_applied_event_unmounts_without_cancellation_records() {
    let (mut ledger, _peer_root) = setup_source_with_peer();
    run(&mut ledger, "mount source /ok fs-o op-ok");
    let out = run(&mut ledger, "unmount source /ok");
    assert!(out.iter().all(|line| !line.contains("cancellation")), "{out:?}");
    assert!(run(&mut ledger, "cancellations").is_empty());
    assert!(!run_text(&mut ledger, "view source").contains("/ok"));
    assert!(!run_text(&mut ledger, "view peer").contains("/ok"));
    run(&mut ledger, "validate");
}

#[test]
fn slave_receiver_partial_event_resumes_and_cancels_like_shared() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create master");
    let shared = run(&mut ledger, "propagation master / shared");
    let group = shared[0].split("shared:").nth(1).unwrap().parse::<u64>().unwrap();
    run(&mut ledger, "namespace create follower");
    run(&mut ledger, &format!("propagation follower / slave {group}"));
    let follower_root = root_mount_id(&mut ledger, "follower");

    run(&mut ledger, "failpoint on propagation.after_first");
    let first = run(&mut ledger, "mount master /slaved fs-s op-slave");
    assert_eq!(bare_value(&first, "pending"), follower_root.to_string());
    assert!(!run_text(&mut ledger, "view follower").contains("/slaved"));

    run(&mut ledger, "unmount master /slaved");
    let cancellations = run_text(&mut ledger, "cancellations");
    assert!(cancellations.contains("operation=op-slave"));
    assert!(cancellations.contains(&format!("target={follower_root}")));
    run(&mut ledger, "validate");
}

#[test]
fn tampered_header_counter_is_rejected_instead_of_reusing_ids() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /a fs-a op-a");
    let encoded = recovery::encode(&ledger.state);
    assert!(encoded.starts_with("MOUNTLEDGER\t3\t2\t3\t1\t1\n"), "{encoded:?}");
    // Same string-mutation style as the owner/ref corruption tests: roll next_mount
    // backwards so a later allocation would overwrite the existing root mount.
    let broken = encoded.replacen("MOUNTLEDGER\t3\t2\t3\t1\t1", "MOUNTLEDGER\t3\t2\t1\t1\t1", 1);
    assert!(recovery::decode(&broken).is_err());
}

#[test]
fn source_parent_is_driven_first_even_when_issuer_is_a_clone() {
    // README-valid topology where the issuing namespace is the shared clone, so its
    // root mount id (2) is larger than the original group member's root id (1).
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create orig");
    run(&mut ledger, "propagation orig / shared");
    run(&mut ledger, "namespace clone orig copy shared");

    run(&mut ledger, "failpoint on propagation.after_first");
    let first = run(&mut ledger, "mount copy /x fs-x op-rev");
    // Source delivery (copy root = target 2) applies first as mount 3; the failure
    // strikes the other group member (orig root = target 1).
    assert_eq!(csv_ids(&first[0]), vec![3]);
    assert_eq!(bare_value(&first, "pending"), "1");
    assert!(run_text(&mut ledger, "view copy").contains("path=/x mount=3"));
    assert!(!run_text(&mut ledger, "view orig").contains("/x"));

    // Revoking the source path now reaches the cancellation path for the pending recipient.
    let unmount = run_text(&mut ledger, "unmount copy /x");
    assert!(unmount.contains("cancellation operation=op-rev reason=source-revoked targets=1"), "{unmount}");
    assert!(run_text(&mut ledger, "cancellations")
        .contains("cancellation operation=op-rev target=1 reason=source-revoked"));

    run(&mut ledger, "failpoint off propagation.after_first");
    let retry = run_text(&mut ledger, "mount copy /x fs-x op-rev");
    assert!(retry.contains("status=cancelled"), "{retry}");
    assert!(retry.contains("cancelled=1"), "{retry}");
    assert_eq!(ledger.state.next_mount, 4, "no mount id is allocated for the cancelled recipient");
    assert!(!run_text(&mut ledger, "view orig").contains("/x"));
    run(&mut ledger, "validate");
}

#[test]
fn revoking_a_pending_delivery_target_parent_records_cancellation() {
    // Nested shared parents: the pending recipient is a shared /data directory in
    // the peer namespace; unmounting that parent before delivery must cancel rather
    // than leave the event stuck on a missing mount.
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create source");
    run(&mut ledger, "mount source /data vol op-data");
    run(&mut ledger, "propagation source /data shared");
    run(&mut ledger, "namespace clone source peer shared");

    run(&mut ledger, "failpoint on propagation.after_first");
    let first = run(&mut ledger, "mount source /data/x fs-x op-x");
    assert_eq!(csv_ids(&first[0]), vec![5]);
    assert_eq!(bare_value(&first, "pending"), "4");

    let unmount = run_text(&mut ledger, "unmount peer /data local");
    assert!(
        unmount.contains("cancellation operation=op-x reason=target-parent-revoked targets=4"),
        "{unmount}"
    );
    assert!(run_text(&mut ledger, "cancellations")
        .contains("cancellation operation=op-x target=4 reason=target-parent-revoked"));

    run(&mut ledger, "failpoint off propagation.after_first");
    let replay = run_text(&mut ledger, "replay op-x");
    assert!(replay.contains("status=cancelled"), "{replay}");
    assert!(replay.contains("cancelled=4"), "{replay}");
    run(&mut ledger, "validate");
    // The peer view stays well-formed after the parent removal.
    let peer_view = run_text(&mut ledger, "view peer");
    assert!(peer_view.contains("path=/ mount=3"));
    assert!(!peer_view.contains("/data"));
}
