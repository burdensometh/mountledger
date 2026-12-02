use std::time::Instant;

use mountledger::Ledger;

fn run(ledger: &mut Ledger, command: &str) {
    ledger
        .execute(command)
        .unwrap_or_else(|error| panic!("{command}: {error}"));
}

/// Original 2000-event propagation workload: after `count` source mounts both
/// peer views must expose exactly `count + 1` entries.
fn shared_clone_workload(count: usize) {
    let mut ledger = Ledger::new();
    run(&mut ledger, "namespace create root");
    run(&mut ledger, "propagation root / shared");
    run(&mut ledger, "namespace clone root peer shared");
    let started = Instant::now();
    for index in 0..count {
        run(
            &mut ledger,
            &format!("mount root /m{index} fs-{index} op-{index}"),
        );
    }
    let elapsed = started.elapsed();
    let root = ledger.execute("view root").unwrap().lines;
    let peer = ledger.execute("view peer").unwrap().lines;
    assert_eq!(root.len(), count + 1);
    assert_eq!(peer.len(), count + 1);
    println!(
        "mounts={count} elapsed_ms={} root_entries={} peer_entries={}",
        elapsed.as_millis(),
        root.len(),
        peer.len()
    );
}

/// One propagation event on a shared root with a peer clone, surrounded by
/// `unrelated` independent shared mount groups. Returns the number of mounts
/// the propagation subsystem inspected while resolving the single event,
/// along with the total mount table size.
fn propagation_with_unrelated_groups(unrelated: usize) -> (u64, usize) {
    let mut ledger = Ledger::new();
    // The tracked group: two peer roots.
    run(&mut ledger, "namespace create tracked-a");
    run(&mut ledger, "propagation tracked-a / shared");
    run(&mut ledger, "namespace clone tracked-a tracked-b shared");

    // `unrelated` disjoint shared mount groups, each with its own peer id.
    for index in 0..unrelated {
        run(&mut ledger, &format!("namespace create noise-{index}"));
        run(&mut ledger, &format!("propagation noise-{index} / shared"));
    }
    let total_mounts = ledger.state.mounts.len();

    let before = ledger.state.propagation_inspections;
    run(&mut ledger, "mount tracked-a /probe probe-fs probe-op");
    let inspections = ledger.state.propagation_inspections - before;

    // The event reaches exactly the two tracked peers and never crosses into
    // an unrelated group.
    let a = ledger.execute("view tracked-a").unwrap().lines.join("\n");
    let b = ledger.execute("view tracked-b").unwrap().lines.join("\n");
    assert!(a.contains("path=/probe"));
    assert!(b.contains("path=/probe"));
    if unrelated > 0 {
        let noise = ledger.execute("view noise-0").unwrap().lines.join("\n");
        assert!(!noise.contains("path=/probe"));
    }

    (inspections, total_mounts)
}

fn main() {
    let count = std::env::args()
        .nth(1)
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(2000);

    shared_clone_workload(count);

    let sweep = [0usize, 50, 500, 2000];
    let mut baseline: Option<u64> = None;
    for unrelated in sweep {
        let (inspections, total_mounts) = propagation_with_unrelated_groups(unrelated);
        println!(
            "unrelated_groups={unrelated} total_mounts={total_mounts} inspections_per_propagation={inspections}"
        );
        match baseline {
            Some(expected) => assert_eq!(
                inspections, expected,
                "propagation inspections grew from {expected} to {inspections} \
                 while adding {unrelated} unrelated mount groups"
            ),
            None => baseline = Some(inspections),
        }
    }
    println!(
        "inspections_per_propagation stayed at {} while the mount table grew to {} entries",
        baseline.unwrap(),
        2 + sweep.last().unwrap()
    );
}
