use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use mountledger::recovery;
use mountledger::Ledger;

fn run(ledger: &mut Ledger, command: &str) -> Vec<String> {
    ledger
        .execute(command)
        .unwrap_or_else(|error| panic!("{command}: {error}"))
        .lines
}

fn run_err(ledger: &mut Ledger, command: &str) -> String {
    ledger
        .execute(command)
        .expect_err(&format!("{command} should fail"))
        .to_string()
}

fn first_ref(lines: &[String]) -> u64 {
    lines[0]
        .split('=')
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    let needle = format!("{key}=");
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(&needle))
        .unwrap_or_else(|| panic!("field {key} missing in {line}"))
}

fn temp_file(name: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("mountledger-transfer-{name}-{nonce}.state"))
}

fn detached_ledger() -> Ledger {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume-A op-data");
    run(&mut ledger, "open n /data");
    run(&mut ledger, "unmount n /data local");
    ledger
}

#[test]
fn transfer_invalidates_old_ref_and_new_ref_reads_detached_instance() {
    let mut ledger = detached_ledger();

    let receipt = run(&mut ledger, "transfer 1 client-b tx-1");
    assert_eq!(receipt[0], "ref=2");
    let new_ref = first_ref(&receipt);
    assert_eq!(new_ref, 2);
    let audit = receipt.join("\n");
    assert!(audit.contains("transfer=tx-1"));
    assert!(audit.contains("old-ref=1"));
    assert!(audit.contains("new-ref=2"));
    assert!(audit.contains("client=client-b"));
    assert!(audit.contains("mount=2"));
    assert!(audit.contains("generation=1"));

    // The old reference number is dead.
    let error = run_err(&mut ledger, "inspect-ref 1");
    assert!(error.contains("reference 1 not found"), "{error}");
    assert!(ledger.execute("close 1").is_err());

    // The new reference still reads the same detached mount at the preserved
    // generation and backing key.
    let inspection = run(&mut ledger, &format!("inspect-ref {new_ref}"));
    assert_eq!(
        inspection[0],
        "ref=2 mount=2 generation=1 fs=volume-A state=detached refs=1"
    );

    // Ownership moved row-for-row: exactly one OpenRef for mount 2 and the
    // mount counter stays at one.
    assert!(ledger.state.refs.contains_key(&2));
    assert!(!ledger.state.refs.contains_key(&1));
    let live = ledger
        .state
        .refs
        .values()
        .filter(|reference| reference.mount == 2)
        .count();
    assert_eq!(live, 1);
    assert_eq!(ledger.state.mounts[&2].refs, 1);
    assert_eq!(ledger.state.transfers["tx-1"].new_ref, 2);

    run(&mut ledger, "validate");
}

#[test]
fn retry_same_transfer_number_replays_receipt_and_never_adds_count() {
    let mut ledger = detached_ledger();

    let first = run(&mut ledger, "transfer 1 client-b tx-retry");
    let second = run(&mut ledger, "transfer 1 client-b tx-retry");
    assert_eq!(
        first, second,
        "lost receipt retry must return the same receipt"
    );
    assert_eq!(first[0], "ref=2");

    // Direct library replay with the same number returns the same identity.
    let record = ledger
        .transfer_ref(1, "client-b", "tx-retry")
        .expect("replay via library");
    assert_eq!(record.new_ref, 2);
    assert_eq!(record.old_ref, 1);

    // Only one reference row exists and the counter did not grow.
    assert_eq!(ledger.state.refs.len(), 1);
    assert_eq!(ledger.state.mounts[&2].refs, 1);
    assert_eq!(
        ledger.state.next_ref, 3,
        "only the initial open and one allocation"
    );
    assert_eq!(ledger.state.transfers.len(), 1);

    // Reusing the transfer number with different arguments is a conflict, not
    // a second transfer.
    let conflict = run_err(&mut ledger, "transfer 1 client-c tx-retry");
    assert!(conflict.contains("transfer conflict"), "{conflict}");
    assert_eq!(ledger.state.refs.len(), 1);
    assert_eq!(ledger.state.mounts[&2].refs, 1);

    // A fresh transfer number against the invalidated old reference fails.
    let stale = run_err(&mut ledger, "transfer 1 client-b tx-new");
    assert!(stale.contains("reference 1 not found"), "{stale}");
    assert_eq!(ledger.state.transfers.len(), 1);

    run(&mut ledger, "validate");
}

#[test]
fn transfer_preserves_generation_when_path_is_remounted() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data old-volume op-old");
    let old_ref = run(&mut ledger, "open n /data")[0]
        .split('=')
        .nth(1)
        .unwrap()
        .to_string();
    run(&mut ledger, "unmount n /data local");
    // A fresh instance now owns the visible path.
    run(&mut ledger, "mount n /data new-volume op-new");

    let receipt = run(&mut ledger, &format!("transfer {old_ref} client-b tx-gen"));
    let new_ref = first_ref(&receipt);
    let inspection = run(&mut ledger, &format!("inspect-ref {new_ref}"));
    assert!(inspection[0].contains("mount=2"));
    assert!(inspection[0].contains("generation=1"));
    assert!(inspection[0].contains("fs=old-volume"));
    assert!(inspection[0].contains("state=detached"));
    let view = run(&mut ledger, "view n").join("\n");
    assert!(view.contains("path=/data mount=3 fs=new-volume"));
}

#[test]
fn checkpoint_reopen_keeps_ownership_for_completed_and_pending_transfers() {
    let path = temp_file("durable");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume-A op-data");
    run(&mut ledger, "open n /data"); // ref 1
    run(&mut ledger, "open n /data"); // ref 2 (two holders of the instance)
    run(&mut ledger, "unmount n /data local");

    // tx-done: receipt came back and the client retried the same number.
    let done_first = run(&mut ledger, "transfer 1 client-a tx-done");
    assert_eq!(done_first[0], "ref=3");
    let done_retry = run(&mut ledger, "transfer 1 client-a tx-done");
    assert_eq!(done_first, done_retry);

    // tx-pending: committed server-side, receipt lost; never retried before
    // the checkpoint (awaiting confirmation).
    let pending = run(&mut ledger, "transfer 2 client-b tx-pending");
    assert_eq!(pending[0], "ref=4");

    run(&mut ledger, &format!("checkpoint {}", path.display()));

    let bytes = fs::read_to_string(&path).unwrap();
    assert!(bytes.contains("T\ttx-done\t1\t3\t2\t1\tclient-a"));
    assert!(bytes.contains("T\ttx-pending\t2\t4\t2\t1\tclient-b"));

    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    run(&mut reopened, "validate");

    // Both ownership outcomes survived identically.
    for (new_ref, fs) in [(3u64, "volume-A"), (4u64, "volume-A")] {
        let inspection = run(&mut reopened, &format!("inspect-ref {new_ref}"));
        assert!(
            inspection[0].contains("mount=2")
                && inspection[0].contains("generation=1")
                && inspection[0].contains(&format!("fs={fs}"))
                && inspection[0].contains("state=detached")
                && inspection[0].contains("refs=2"),
            "ref {new_ref}: {}",
            inspection[0]
        );
    }
    assert!(run_err(&mut reopened, "inspect-ref 1").contains("not found"));
    assert!(run_err(&mut reopened, "inspect-ref 2").contains("not found"));

    // Retrying either transfer number after reopen returns the same new ref
    // and does not increase reference accounting.
    let retry_done = run(&mut reopened, "transfer 1 client-a tx-done");
    assert_eq!(retry_done[0], "ref=3");
    let retry_pending = run(&mut reopened, "transfer 2 client-b tx-pending");
    assert_eq!(retry_pending[0], "ref=4");
    assert_eq!(reopened.state.mounts[&2].refs, 2);
    assert_eq!(
        reopened
            .state
            .refs
            .values()
            .filter(|r| r.mount == 2)
            .count(),
        2
    );
    assert_eq!(reopened.state.next_ref, 5);
    assert_eq!(reopened.state.transfers.len(), 2);

    // Releasing the new references reclaims the detached instance once the
    // last row closes; the transfer tombstones keep validation green.
    let close_3 = run(&mut reopened, "close 3");
    assert!(close_3[0].contains("reclaimed=false"));
    assert!(reopened.state.mounts.contains_key(&2));
    let close_4 = run(&mut reopened, "close 4");
    assert!(close_4[0].contains("reclaimed=true"));
    assert!(!reopened.state.mounts.contains_key(&2));
    run(&mut reopened, "validate");

    // A late retry after release still replays the original identity and never
    // creates reference state.
    let late = run(&mut reopened, "transfer 1 client-a tx-done");
    assert_eq!(late[0], "ref=3");
    assert!(reopened.state.refs.is_empty());
    run(&mut reopened, "validate");

    let _ = fs::remove_file(path);
}

#[test]
fn transfer_accepts_aliases_keyvalue_flags_and_quoted_clients() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data volume op");
    for _ in 0..5 {
        run(&mut ledger, "open n /data");
    }
    run(&mut ledger, "unmount n /data local");

    // Canonical positional form.
    let a = run(&mut ledger, "transfer 1 client-b tx-a");
    assert_eq!(first_ref(&a), 6);
    assert_eq!(field(&a[1], "client"), "client-b");

    // Command alias with canonical argument order.
    let b = run(&mut ledger, "transfer-ref 2 client-c tx-b");
    assert_eq!(first_ref(&b), 7);

    // key=value form.
    let c = run(&mut ledger, "transfer ref=3 client=client-d id=tx-c");
    assert_eq!(first_ref(&c), 8);
    assert_eq!(field(&c[1], "transfer"), "tx-c");

    // --flag form.
    let d = run(&mut ledger, "transfer 4 --client client-e --id tx-d");
    assert_eq!(first_ref(&d), 9);
    assert_eq!(field(&d[1], "client"), "client-e");

    // Two positional arguments: REF TRANSFER_ID (client defaults locally).
    let e = run(&mut ledger, "transfer 5 tx-e");
    assert_eq!(first_ref(&e), 10);
    assert_eq!(ledger.state.transfers["tx-e"].client, "local");

    // Quoted client name containing spaces survives tokenization and
    // checkpoint escaping.
    let mut ledger2 = Ledger::new();
    run(&mut ledger2, "namespace create n");
    run(&mut ledger2, "mount n /data volume op");
    run(&mut ledger2, "open n /data");
    let f = run(&mut ledger2, r#"transfer 1 "client with space" tx-f"#);
    assert_eq!(first_ref(&f), 2);
    assert_eq!(ledger2.state.transfers["tx-f"].client, "client with space");
    let encoded = recovery::encode(&ledger2.state);
    let decoded = recovery::decode(&encoded).unwrap();
    assert_eq!(decoded.transfers["tx-f"].client, "client with space");
    recovery::validate(&decoded).unwrap();

    // A retry with swapped positional order is still recognized via the
    // durable transfer number and returns the byte-identical receipt.
    let swapped = run(&mut ledger, "transfer 1 tx-a client-b");
    assert_eq!(swapped, a);

    // Every one of the five original reference rows was replaced once: the
    // mount counter remains five and no extra rows were created by retries.
    assert_eq!(ledger.state.mounts[&2].refs, 5);
    assert_eq!(
        ledger.state.refs.values().filter(|r| r.mount == 2).count(),
        5
    );
    assert_eq!(ledger.state.transfers.len(), 5);
    run(&mut ledger, "validate");
}

#[test]
fn corrupted_transfer_records_are_rejected_by_reopen_validation() {
    let mut ledger = detached_ledger();
    run(&mut ledger, "transfer 1 client-b tx-1");
    let encoded = recovery::encode(&ledger.state);
    assert!(encoded.contains("T\ttx-1\t1\t2\t2\t1\tclient-b"));

    // Generation tampering between the T record and the R row is detected.
    let broken_generation = encoded.replace(
        "T\ttx-1\t1\t2\t2\t1\tclient-b",
        "T\ttx-1\t1\t2\t2\t99\tclient-b",
    );
    assert!(recovery::decode(&broken_generation).is_err());

    // A checkpoint where the transfer's invalidated old reference row is
    // resurrected (with matching counts) is rejected by the transfer rule.
    let mut state = recovery::decode(&encoded).unwrap();
    state.refs.insert(
        1,
        mountledger::model::OpenRef {
            id: 1,
            mount: 2,
            generation: 1,
        },
    );
    state.mounts.get_mut(&2).unwrap().refs = 2;
    let error = recovery::validate(&state).unwrap_err();
    assert!(
        error.to_string().contains("old reference 1 is still open"),
        "{error}"
    );

    // Unknown checkpoint version is still refused.
    let future = encoded.replacen("MOUNTLEDGER\t3\t", "MOUNTLEDGER\t99\t", 1);
    assert!(recovery::decode(&future).is_err());
}

#[test]
fn legacy_v1_and_v2_checkpoints_still_decode() {
    let v2 = "MOUNTLEDGER\t2\t2\t2\t1\t1\n\
N\t1\tn\t1\n\
M\t1\t1\t-\t\tnamespace:n\t0\tprivate\tvisible\t0\t1\t-\t/\n";
    let state = recovery::decode(v2).expect("v2 checkpoint decodes");
    assert_eq!(state.namespaces[&1].name, "n");
    recovery::validate(&state).unwrap();

    let v1 = "MOUNTLEDGER\t1\t2\t2\t1\n\
N\t1\tn\t1\n\
M\t1\t1\t-\t\tnamespace:n\t0\tvisible\t0\t1\t/\n";
    let state = recovery::decode(v1).expect("v1 checkpoint decodes");
    assert_eq!(state.namespaces[&1].name, "n");
    recovery::validate(&state).unwrap();
}

#[test]
fn cli_binary_serves_transfer_over_stdin() {
    let bin = env!("CARGO_BIN_EXE_mountledger");
    let mut child = Command::new(bin)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "namespace create n").unwrap();
        writeln!(stdin, "mount n /data vol op").unwrap();
        writeln!(stdin, "open n /data").unwrap();
        writeln!(stdin, "unmount n /data local").unwrap();
        writeln!(stdin, "transfer 1 client-stdin tx-stdin").unwrap();
        writeln!(stdin, "inspect-ref 2").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("transfer ref=2"), "{stdout}");
    assert!(stdout.contains("transfer=tx-stdin"), "{stdout}");
    assert!(
        stdout.contains("ref=2 mount=2 generation=1 fs=vol state=detached"),
        "{stdout}"
    );
}

#[test]
fn transfer_is_available_through_public_library_paths() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /data vol op");
    run(&mut ledger, "open n /data");
    run(&mut ledger, "unmount n /data local");

    // Feature-namespaced entry point.
    let record = mountledger::transfer::transfer(&mut ledger.state, 1, "client-api", "tx-api")
        .expect("transfer via mountledger::transfer");
    assert_eq!(record.new_ref, 2);
    assert_eq!(record.old_ref, 1);
    assert_eq!(record.mount, 2);
    assert_eq!(record.generation, 1);
    assert_eq!(record.client, "client-api");

    // The refs module entry point and the Ledger method replay the same record.
    let again = mountledger::refs::transfer(&mut ledger.state, 1, "client-api", "tx-api")
        .expect("replay via mountledger::refs");
    assert_eq!(again.new_ref, 2);
    let via_method = ledger
        .transfer_ref(1, "client-api", "tx-api")
        .expect("replay via Ledger::transfer_ref");
    assert_eq!(via_method.new_ref, 2);

    assert_eq!(ledger.state.refs.len(), 1);
    assert_eq!(ledger.state.mounts[&2].refs, 1);
    ledger.execute("validate").unwrap();
}
