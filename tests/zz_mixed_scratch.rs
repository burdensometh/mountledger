use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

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
        .expect_err(&format!("expected error for {command}"))
        .to_string()
}

fn view(ledger: &mut Ledger, ns: &str) -> String {
    run(ledger, &format!("view {ns}")).join("\n")
}

fn temp_file(name: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("mountledger-zz-{name}-{nonce}.state"))
}

/// Build the canonical source topology used by the mixed-clone acceptance tests:
/// / is shared group 1; /keep is shared group 2; /cut slaves group 1 and has
/// a child /cut/inner.
fn build_source(ledger: &mut Ledger) {
    run(ledger, "namespace create source");
    run(ledger, "propagation source / shared");
    run(ledger, "mount source /keep fs-keep op-keep");
    run(ledger, "mount source /cut fs-cut op-cut");
    run(ledger, "mount source /cut/inner fs-inner op-inner");
    run(ledger, "propagation source /keep shared");
    run(ledger, "propagation source /cut slave 1");
}

#[test]
fn mixed_clone_inherits_identity_and_cuts_listed_subtree_with_descendants() {
    let mut ledger = Ledger::new();
    build_source(&mut ledger);

    let out = run(&mut ledger, "namespace clone-mixed source dst /cut");
    assert!(out[0].starts_with("namespace="), "{}", out[0]);

    let dst = view(&mut ledger, "dst");
    // Unlisted root inherits source root identity: shared:1.
    assert!(
        dst.contains("path=/ mount=") && dst.contains("propagation=shared:1"),
        "root:\n{dst}"
    );
    // Unlisted /keep inherits its own shared group 2.
    assert!(
        dst.contains("path=/keep") && dst.contains("propagation=shared:2"),
        "/keep:\n{dst}"
    );
    // Listed /cut and its descendant are both private.
    for line in dst.lines() {
        if line.contains("path=/cut ") || line.contains("path=/cut/inner") {
            assert!(
                line.contains("propagation=private"),
                "cut subtree not private: {line}"
            );
        }
    }
    assert!(
        dst.contains("path=/cut/inner"),
        "descendant must be cloned:\n{dst}"
    );
    // Source topology is untouched.
    let src = view(&mut ledger, "source");
    assert!(src.contains("path=/cut ") && src.contains("propagation=slave:1"));
    assert!(src.contains("path=/keep ") && src.contains("propagation=shared:2"));
    run(&mut ledger, "validate");
}

#[test]
fn all_command_grammars_route_to_same_mixed_clone() {
    let cases: &[(&str, &str)] = &[
        ("namespace clone-mixed source g1 /cut", "g1"),
        ("namespace clone source g2 mixed /cut", "g2"),
        ("namespace clone source g3 shared /cut", "g3"),
        ("namespace clone source g4 /cut", "g4"),
        ("clone-mixed source g5 /cut", "g5"),
        ("namespace clone-mixed source g6 --private /cut", "g6"),
        ("namespace clone source g7 mixed --private=/cut", "g7"),
        ("namespace clone-mixed source g8 private /cut", "g8"),
    ];
    for (command, name) in cases {
        let mut ledger = Ledger::new();
        build_source(&mut ledger);
        run(&mut ledger, command);
        let view_text = view(&mut ledger, name);
        assert!(
            view_text.contains("path=/keep") && view_text.contains("shared:2"),
            "{command}:\n{view_text}"
        );
        for line in view_text.lines() {
            if line.contains("path=/cut") {
                assert!(line.contains("propagation=private"), "{command}: {line}");
            }
        }
        run(&mut ledger, "validate");
    }
}

#[test]
fn post_clone_source_mounts_sync_shared_but_not_private() {
    let mut ledger = Ledger::new();
    build_source(&mut ledger);
    run(&mut ledger, "namespace clone-mixed source dst /cut");

    // Event under the inherited shared /keep (group 2) must reach dst /keep.
    let created = run(&mut ledger, "mount source /keep/child fs-kc op-kc");
    assert!(created[0].contains(','), "fan-out ids: {}", created[0]);
    let dst = view(&mut ledger, "dst");
    assert!(
        dst.contains("path=/keep/child"),
        "shared region did not sync:\n{dst}"
    );

    // Event at source root (group 1) reaches dst root and the SOURCE /cut
    // slave receiver, but must not land inside dst's private /cut subtree.
    run(&mut ledger, "mount source /root-event fs-re op-re");
    let dst = view(&mut ledger, "dst");
    assert!(
        dst.contains("path=/root-event"),
        "root shared event missing:\n{dst}"
    );
    assert!(
        !dst.contains("/cut/root-event"),
        "private subtree received event:\n{dst}"
    );
    let src = view(&mut ledger, "source");
    assert!(
        src.contains("path=/cut/root-event"),
        "source slave relation must remain:\n{src}"
    );

    // Events originating inside dst's private subtree stay local.
    run(&mut ledger, "mount dst /cut/local-child fs-x op-x");
    let src = view(&mut ledger, "source");
    assert!(
        !src.contains("/cut/local-child"),
        "private clone leaked event to source:\n{src}"
    );
    let dst2 = view(&mut ledger, "dst");
    assert!(dst2.contains("path=/cut/local-child"));

    // Shared region stays bidirectionally synchronized.
    run(&mut ledger, "mount dst /keep/from-dst fs-y op-y");
    assert!(view(&mut ledger, "source").contains("path=/keep/from-dst"));
    run(&mut ledger, "validate");
}

#[test]
fn failed_mapping_leaves_no_namespace_and_state_is_identical() {
    let mut ledger = Ledger::new();
    build_source(&mut ledger);
    let snapshot = ledger.state.clone();

    let error = run_err(&mut ledger, "namespace clone-mixed ghost dst /cut");
    assert!(error.contains("namespace ghost not found"), "{error}");
    assert_eq!(
        ledger.state, snapshot,
        "state changed after source-not-found"
    );

    let error = run_err(
        &mut ledger,
        "namespace clone-mixed source dst /does-not-exist",
    );
    assert!(error.contains("not found"), "{error}");
    assert_eq!(
        ledger.state, snapshot,
        "state changed after bad private path"
    );
    assert!(ledger.execute("view dst").is_err());

    // A nested bad path among good ones also rolls back the whole clone.
    let error = run_err(&mut ledger, "namespace clone source dst2 mixed /cut /nope");
    assert!(error.contains("not found"), "{error}");
    assert_eq!(ledger.state, snapshot);
    assert!(ledger.execute("view dst2").is_err());

    // Name collision is rejected before any mutation.
    run(&mut ledger, "namespace create existing");
    let before_collision = ledger.state.clone();
    let error = run_err(&mut ledger, "namespace clone-mixed source existing /cut");
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(ledger.state, before_collision);

    // Source tree and ids remain fully usable; a retry with a valid list works.
    run(&mut ledger, "namespace clone-mixed source dst /cut");
    assert!(view(&mut ledger, "dst").contains("path=/cut/inner"));
    run(&mut ledger, "validate");
}

#[test]
fn failpoint_during_mapping_rolls_back_and_retry_succeeds() {
    let mut ledger = Ledger::new();
    build_source(&mut ledger);
    run(&mut ledger, "failpoint on clone.after_map");
    let error = ledger
        .execute("namespace clone source dst mixed /cut")
        .unwrap_err()
        .to_string();
    assert!(error.contains("failpoint"), "{error}");
    assert!(
        ledger.execute("view dst").is_err(),
        "half namespace remained"
    );
    run(&mut ledger, "failpoint off clone.after_map");
    run(&mut ledger, "namespace clone source dst mixed /cut");
    let dst = view(&mut ledger, "dst");
    assert!(dst.contains("path=/keep") && dst.contains("shared:2"));
    assert!(dst
        .lines()
        .filter(|l| l.contains("path=/cut"))
        .all(|l| l.contains("private")));
    run(&mut ledger, "validate");
}

#[test]
fn listing_root_makes_whole_clone_private() {
    let mut ledger = Ledger::new();
    build_source(&mut ledger);
    run(&mut ledger, "namespace clone-mixed source whole /");
    let whole = view(&mut ledger, "whole");
    assert!(
        whole.lines().all(|l| l.contains("propagation=private")),
        "{whole}"
    );
    // Behaves like the baseline private clone.
    run(&mut ledger, "mount source /later fs-later op-later");
    assert!(!whole.contains("/later"));
    assert!(!view(&mut ledger, "whole").contains("/later"));
    run(&mut ledger, "validate");
}

#[test]
fn overlapping_and_nested_listings_are_unioned() {
    let mut ledger = Ledger::new();
    build_source(&mut ledger);
    run(
        &mut ledger,
        "namespace clone-mixed source dst /cut /cut/inner /cut",
    );
    let dst = view(&mut ledger, "dst");
    for line in dst.lines() {
        if line.contains("path=/cut") {
            assert!(line.contains("private"), "{line}");
        }
        if line.contains("path=/keep ") {
            assert!(line.contains("shared:2"), "{line}");
        }
    }
    run(&mut ledger, "validate");
}

#[test]
fn mixed_clone_survives_checkpoint_roundtrip() {
    let path = temp_file("mixed");
    let mut ledger = Ledger::new();
    build_source(&mut ledger);
    run(&mut ledger, "namespace clone-mixed source dst /cut");
    run(&mut ledger, "mount source /keep/child fs-kc op-kc");
    run(&mut ledger, &format!("checkpoint {}", path.display()));

    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    run(&mut reopened, "validate");
    let dst = view(&mut reopened, "dst");
    assert!(dst.contains("path=/keep/child"));
    assert!(dst.contains("propagation=shared:2"));
    assert!(dst
        .lines()
        .filter(|l| l.contains("path=/cut"))
        .all(|l| l.contains("private")));
    // Propagation still works after reopen.
    run(&mut reopened, "mount source /keep/after-reopen fs-ar op-ar");
    assert!(view(&mut reopened, "dst").contains("path=/keep/after-reopen"));
    let _ = fs::remove_file(path);
}

#[test]
fn library_api_clone_mixed_accepts_string_slices() {
    let mut ledger = Ledger::new();
    build_source(&mut ledger);
    let id = ledger
        .clone_mixed("source", "api-dst", &[String::from("/cut")])
        .unwrap();
    assert!(id > 0);
    let id2 = ledger.clone_mixed("source", "api-dst2", &["/cut"]).unwrap();
    assert_ne!(id, id2);
    assert!(view(&mut ledger, "api-dst").contains("propagation=private"));
    run(&mut ledger, "validate");
}
