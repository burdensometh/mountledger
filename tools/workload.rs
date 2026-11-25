use std::time::Instant;

use mountledger::Ledger;

fn main() {
    let count = std::env::args().nth(1).and_then(|value| value.parse::<usize>().ok()).unwrap_or(2000);
    let mut ledger = Ledger::new();
    ledger.execute("namespace create root").unwrap();
    ledger.execute("propagation root / shared").unwrap();
    ledger.execute("namespace clone root peer shared").unwrap();
    let started = Instant::now();
    for index in 0..count {
        ledger.execute(&format!("mount root /m{index} fs-{index} op-{index}")).unwrap();
    }
    let elapsed = started.elapsed();
    let root = ledger.execute("view root").unwrap().lines;
    let peer = ledger.execute("view peer").unwrap().lines;
    assert_eq!(root.len(), count + 1);
    assert_eq!(peer.len(), count + 1);
    println!("mounts={count} elapsed_ms={} root_entries={} peer_entries={}", elapsed.as_millis(), root.len(), peer.len());
}

