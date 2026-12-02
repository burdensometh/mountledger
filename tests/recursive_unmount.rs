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

fn first_ref(lines: &[String]) -> u64 {
    lines[0].split('=').nth(1).unwrap().parse().unwrap()
}

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    let needle = format!("{key}=");
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(&needle))
        .unwrap_or_else(|| panic!("field {key} missing in {line}"))
}

fn view_id(ledger: &mut Ledger, namespace: &str, path: &str) -> u64 {
    let view = ledger.execute(&format!("view {namespace}")).unwrap().lines;
    let prefix = format!("path={path} ");
    let line = view
        .iter()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("view {namespace} has no {path}: {view:?}"));
    field(line, "mount").parse().unwrap()
}

fn temp_file(name: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("mountledger-recursive-{name}-{nonce}.state"))
}

#[test]
fn recursive_unmount_hides_the_whole_subtree_at_once() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /a fs-a op-a");
    run(&mut ledger, "mount n /a/b fs-b op-b");
    run(&mut ledger, "mount n /a/b/c fs-c op-c");
    run(&mut ledger, "mount n /a/d fs-d op-d");

    let before = run(&mut ledger, "view n");
    let a = {
        let prefix = "path=/a ";
        field(before.iter().find(|l| l.starts_with(prefix)).unwrap(), "mount")
            .parse::<u64>()
            .unwrap()
    };
    let ab = view_id(&mut ledger, "n", "/a/b");
    let abc = view_id(&mut ledger, "n", "/a/b/c");
    let ad = view_id(&mut ledger, "n", "/a/d");

    let output = run(&mut ledger, "unmount n /a");
    let ids: Vec<u64> = output[0]
        .strip_prefix("mounts=")
        .unwrap()
        .split(',')
        .map(|value| value.parse().unwrap())
        .collect();
    for expected in [a, ab, abc, ad] {
        assert!(ids.contains(&expected), "unmount output misses {expected}: {ids:?}");
    }

    let view = run(&mut ledger, "view n").join("\n");
    assert!(!view.contains("path=/a"), "whole subtree must disappear: {view}");
    assert!(view.contains("path=/ "), "namespace root must remain: {view}");

    // New lookups cannot reach any level of the detached subtree.
    assert!(ledger.execute("open n /a").is_err());
    assert!(ledger.execute("open n /a/b").is_err());
    assert!(ledger.execute("open n /a/b/c").is_err());
    assert!(ledger.execute("unmount n /a").is_err());
    ledger.execute("validate").unwrap();

    // With no open references the unreferenced subtree is reclaimed bottom-up.
    for removed in [a, ab, abc, ad] {
        assert!(!ledger.state.mounts.contains_key(&removed));
    }
    assert_eq!(ledger.state.mounts.len(), 1, "only the namespace root remains");
}

#[test]
fn refs_at_every_level_remain_readable_and_cascade_reclaim_bottom_up() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /a fs-a op-a");
    run(&mut ledger, "mount n /a/b fs-b op-b");
    run(&mut ledger, "mount n /a/b/c fs-c op-c");

    let a = view_id(&mut ledger, "n", "/a");
    let b = view_id(&mut ledger, "n", "/a/b");
    let c = view_id(&mut ledger, "n", "/a/b/c");
    let ref_a = first_ref(&run(&mut ledger, "open n /a"));
    let ref_b = first_ref(&run(&mut ledger, "open n /a/b"));
    let ref_c = first_ref(&run(&mut ledger, "open n /a/b/c"));

    run(&mut ledger, "unmount n /a");

    // Every held instance is still inspectable through its original reference,
    // keeping its original identity, backing key and detached state.
    let inspect_c = run(&mut ledger, &format!("inspect-ref {ref_c}"));
    assert!(inspect_c[0].contains(&format!("mount={c}")));
    assert!(inspect_c[0].contains("fs=fs-c"));
    assert!(inspect_c[0].contains("state=detached"));
    let inspect_b = run(&mut ledger, &format!("inspect-ref {ref_b}"));
    assert!(inspect_b[0].contains(&format!("mount={b}")));
    assert!(inspect_b[0].contains("fs=fs-b"));
    let inspect_a = run(&mut ledger, &format!("inspect-ref {ref_a}"));
    assert!(inspect_a[0].contains(&format!("mount={a}")));
    assert!(inspect_a[0].contains("fs=fs-a"));
    assert!(inspect_a[0].contains("state=detached"));
    assert!(ledger.state.mounts.contains_key(&a));
    assert!(ledger.state.mounts.contains_key(&b));
    assert!(ledger.state.mounts.contains_key(&c));

    // Release the deepest descendant first: c is reclaimed; b and a survive
    // because they still hold references (and a still has descendant b).
    let close_c = run(&mut ledger, &format!("close {ref_c}"));
    assert!(close_c[0].contains("reclaimed=true"));
    assert!(!ledger.state.mounts.contains_key(&c));
    assert!(ledger.state.mounts.contains_key(&b));
    assert!(ledger.state.mounts.contains_key(&a));
    assert!(run(&mut ledger, &format!("inspect-ref {ref_b}"))[0].contains("state=detached"));
    assert!(run(&mut ledger, &format!("inspect-ref {ref_a}"))[0].contains("state=detached"));

    // Releasing b removes b and cascades: a still has its own open reference,
    // so the parent instance must survive this step.
    let close_b = run(&mut ledger, &format!("close {ref_b}"));
    assert!(close_b[0].contains("reclaimed=true"));
    assert!(!ledger.state.mounts.contains_key(&b));
    assert!(ledger.state.mounts.contains_key(&a), "parent waits for its own reference");
    assert!(run(&mut ledger, &format!("inspect-ref {ref_a}"))[0].contains("fs=fs-a"));

    // Last own reference released: the parent is now reclaimed.
    let close_a = run(&mut ledger, &format!("close {ref_a}"));
    assert!(close_a[0].contains("reclaimed=true"));
    assert!(!ledger.state.mounts.contains_key(&a));
    ledger.execute("validate").unwrap();
}

#[test]
fn parent_without_own_ref_waits_for_referenced_descendant() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /a fs-a op-a");
    run(&mut ledger, "mount n /a/b fs-b op-b");
    let a = view_id(&mut ledger, "n", "/a");
    let b = view_id(&mut ledger, "n", "/a/b");
    let ref_b = first_ref(&run(&mut ledger, "open n /a/b"));

    run(&mut ledger, "unmount n /a");
    // The parent has no reference of its own, but its descendant b is held.
    assert!(ledger.state.mounts.contains_key(&a));
    assert!(ledger.state.mounts.contains_key(&b));
    assert_eq!(ledger.state.mounts[&a].refs, 0);
    assert_eq!(ledger.state.mounts[&b].refs, 1);

    let close_b = run(&mut ledger, &format!("close {ref_b}"));
    assert!(close_b[0].contains("reclaimed=true"));
    // Closing the descendant cascades bottom-up and reclaims the parent too.
    assert!(!ledger.state.mounts.contains_key(&b));
    assert!(!ledger.state.mounts.contains_key(&a));
    ledger.execute("validate").unwrap();
}

#[test]
fn remounting_after_recursive_detach_does_not_touch_old_instances() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /a fs-old-a op-a");
    run(&mut ledger, "mount n /a/b fs-old-b op-b");
    let old_b = view_id(&mut ledger, "n", "/a/b");
    let ref_b = first_ref(&run(&mut ledger, "open n /a/b"));

    run(&mut ledger, "unmount n /a");

    // Rebuild the same paths with fresh instances.
    run(&mut ledger, "mount n /a fs-new-a op-a-2");
    run(&mut ledger, "mount n /a/b fs-new-b op-b-2");
    let view = run(&mut ledger, "view n").join("\n");
    assert!(view.contains("fs=fs-new-a"));
    assert!(view.contains("fs=fs-new-b"));
    assert!(!view.contains("fs=fs-old"));

    // The old reference still reads the original detached instance.
    let inspect = run(&mut ledger, &format!("inspect-ref {ref_b}"));
    assert!(inspect[0].contains(&format!("mount={old_b}")));
    assert!(inspect[0].contains("fs=fs-old-b"));
    assert!(inspect[0].contains("state=detached"));

    run(&mut ledger, &format!("close {ref_b}"));
    ledger.execute("validate").unwrap();
}

#[test]
fn recursive_detached_subtree_survives_checkpoint_reopen_and_cascade() {
    let path = temp_file("roundtrip");
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    run(&mut ledger, "mount n /a fs-a op-a");
    run(&mut ledger, "mount n /a/b fs-b op-b");
    run(&mut ledger, "mount n /a/b/c fs-c op-c");
    let a = view_id(&mut ledger, "n", "/a");
    let b = view_id(&mut ledger, "n", "/a/b");
    let c = view_id(&mut ledger, "n", "/a/b/c");
    let ref_a = first_ref(&run(&mut ledger, "open n /a"));
    let ref_c = first_ref(&run(&mut ledger, "open n /a/b/c"));
    run(&mut ledger, "unmount n /a");
    run(&mut ledger, &format!("checkpoint {}", path.display()));

    let mut reopened = Ledger::new();
    run(&mut reopened, &format!("reopen {}", path.display()));
    assert!(run(&mut reopened, &format!("inspect-ref {ref_a}"))[0]
        .contains(&format!("mount={a}")));
    assert!(run(&mut reopened, &format!("inspect-ref {ref_a}"))[0].contains("state=detached"));
    assert!(run(&mut reopened, &format!("inspect-ref {ref_c}"))[0]
        .contains(&format!("mount={c}")));
    assert!(run(&mut reopened, &format!("inspect-ref {ref_c}"))[0].contains("fs=fs-c"));
    reopened.execute("validate").unwrap();

    run(&mut reopened, &format!("close {ref_c}"));
    // c is the closed reference's instance; b had no reference of its own and
    // its last descendant c is now gone, so the cascade reclaims b too.
    assert!(!reopened.state.mounts.contains_key(&c));
    assert!(!reopened.state.mounts.contains_key(&b));
    assert!(reopened.state.mounts.contains_key(&a), "a is still held by ref_a");
    run(&mut reopened, &format!("close {ref_a}"));
    assert!(!reopened.state.mounts.contains_key(&a));
    reopened.execute("validate").unwrap();
    let _ = fs::remove_file(&path);
}

#[test]
fn propagated_recursive_unmount_uses_the_same_boundary_in_every_peer() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create src");
    // Build the full subtree first, then share the root and clone a peer so the
    // peer carries an identical copy of the whole boundary tree.
    run(&mut ledger, "mount src /a fs-a op-a");
    run(&mut ledger, "mount src /a/b fs-b op-b");
    run(&mut ledger, "mount src /a/b/c fs-c op-c");
    run(&mut ledger, "mount src /a/d fs-d op-d");
    run(&mut ledger, "propagation src / shared");
    run(&mut ledger, "namespace clone src peer shared");

    let src_a = view_id(&mut ledger, "src", "/a");
    let src_b = view_id(&mut ledger, "src", "/a/b");
    let src_c = view_id(&mut ledger, "src", "/a/b/c");
    let src_d = view_id(&mut ledger, "src", "/a/d");
    let peer_a = view_id(&mut ledger, "peer", "/a");
    let peer_b = view_id(&mut ledger, "peer", "/a/b");
    let peer_c = view_id(&mut ledger, "peer", "/a/b/c");
    let peer_d = view_id(&mut ledger, "peer", "/a/d");
    assert_ne!(src_a, peer_a);

    // Hold references inside the peer subtree across the unmount.
    let peer_ref_b = first_ref(&run(&mut ledger, "open peer /a/b"));
    let peer_ref_c = first_ref(&run(&mut ledger, "open peer /a/b/c"));

    let output = run(&mut ledger, "unmount src /a propagate");
    let ids: Vec<u64> = output[0]
        .strip_prefix("mounts=")
        .unwrap()
        .split(',')
        .map(|value| value.parse().unwrap())
        .collect();
    for id in [src_a, src_b, src_c, src_d, peer_a, peer_b, peer_c, peer_d] {
        assert!(ids.contains(&id), "propagated unmount output misses {id}: {ids:?}");
    }

    // Both peers lose the entire corresponding subtree from new lookup.
    let src_view = run(&mut ledger, "view src").join("\n");
    let peer_view = run(&mut ledger, "view peer").join("\n");
    assert!(!src_view.contains("path=/a"), "source view: {src_view}");
    assert!(!peer_view.contains("path=/a"), "peer view: {peer_view}");
    assert!(src_view.contains("path=/ "));
    assert!(peer_view.contains("path=/ "));

    // Peer references keep reading the peer's original instances.
    let inspect_b = run(&mut ledger, &format!("inspect-ref {peer_ref_b}"));
    assert!(inspect_b[0].contains(&format!("mount={peer_b}")));
    assert!(inspect_b[0].contains("fs=fs-b"));
    assert!(inspect_b[0].contains("state=detached"));
    let inspect_c = run(&mut ledger, &format!("inspect-ref {peer_ref_c}"));
    assert!(inspect_c[0].contains(&format!("mount={peer_c}")));
    assert!(inspect_c[0].contains("fs=fs-c"));
    assert!(inspect_c[0].contains("state=detached"));
    ledger.execute("validate").unwrap();

    // Release the peer subtree bottom-up; the cascade reclaims the peer
    // boundary chain while the source side (no refs) was already reclaimed.
    run(&mut ledger, &format!("close {peer_ref_c}"));
    assert!(!ledger.state.mounts.contains_key(&peer_c));
    assert!(ledger.state.mounts.contains_key(&peer_b));
    run(&mut ledger, &format!("close {peer_ref_b}"));
    assert!(!ledger.state.mounts.contains_key(&peer_b));
    assert!(!ledger.state.mounts.contains_key(&peer_a));
    for id in [src_a, src_b, src_c, src_d] {
        assert!(!ledger.state.mounts.contains_key(&id));
    }
    ledger.execute("validate").unwrap();

    // A later local unmount of the still-visible root path is unaffected.
    assert!(ledger.execute("unmount peer /nonexistent").is_err());
}

#[test]
fn local_unmount_does_not_touch_peer_copy() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create src");
    run(&mut ledger, "propagation src / shared");
    run(&mut ledger, "namespace clone src peer shared");
    // The /a mount fans out through the shared root; /a/b is mounted under the
    // private /a instance and therefore stays local to src.
    run(&mut ledger, "mount src /a fs-a op-a");
    run(&mut ledger, "mount src /a/b fs-b op-b");
    assert!(run(&mut ledger, "view peer").join("\n").contains("path=/a"));

    run(&mut ledger, "unmount src /a local");
    assert!(!run(&mut ledger, "view src").join("\n").contains("path=/a"));
    // The peer's own /a copy is untouched by a local unmount.
    let peer_view = run(&mut ledger, "view peer").join("\n");
    assert!(peer_view.contains("path=/a"), "peer /a must survive local unmount: {peer_view}");
    assert!(peer_view.contains("path=/ "));
    ledger.execute("validate").unwrap();
}

#[test]
fn propagated_recursive_unmount_reaches_slave_peer_boundary() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create master");
    run(&mut ledger, "mount master /a fs-a op-a");
    run(&mut ledger, "mount master /a/b fs-b op-b");
    let shared_output = run(&mut ledger, "propagation master / shared");
    let group = field(&shared_output[0], "propagation")
        .strip_prefix("shared:")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    run(&mut ledger, "namespace clone master follower shared");
    run(&mut ledger, &format!("propagation follower / slave {group}"));

    let master_a = view_id(&mut ledger, "master", "/a");
    let master_b = view_id(&mut ledger, "master", "/a/b");
    let follower_a = view_id(&mut ledger, "follower", "/a");
    let follower_b = view_id(&mut ledger, "follower", "/a/b");

    run(&mut ledger, "unmount master /a propagate");
    assert!(!run(&mut ledger, "view master").join("\n").contains("path=/a"));
    assert!(!run(&mut ledger, "view follower").join("\n").contains("path=/a"));
    for id in [master_a, master_b, follower_a, follower_b] {
        assert!(!ledger.state.mounts.contains_key(&id));
    }
    ledger.execute("validate").unwrap();
}

#[test]
fn namespace_root_unmount_remains_rejected() {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create n");
    let error = ledger.execute("unmount n /").unwrap_err();
    assert!(error.to_string().contains("root cannot be unmounted"), "{error}");
    ledger.execute("validate").unwrap();
}
