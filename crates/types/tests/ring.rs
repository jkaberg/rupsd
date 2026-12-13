//! The driver-agnostic transaction ring.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::time::Duration;

use rupsd_types::{BootTime, RingEntry, RingOutcome, TransactionRing};

fn entry(ms: u64, op: &str) -> RingEntry {
    RingEntry {
        at: BootTime(Duration::from_millis(ms)),
        op: op.into(),
        detail: "d".into(),
        outcome: RingOutcome::Ok,
        duration: Duration::from_millis(3),
    }
}

#[test]
fn keeps_the_last_n_in_order() {
    let mut r = TransactionRing::new(3);
    for i in 0..5u64 {
        r.push(entry(i * 10, &format!("op{i}")));
    }
    let ops: Vec<&str> = r.entries().map(|e| e.op.as_str()).collect();
    assert_eq!(ops, ["op2", "op3", "op4"]);
}

#[test]
fn capacity_bounds_the_length() {
    let mut r = TransactionRing::new(4);
    for i in 0..100u64 {
        r.push(entry(i, "x"));
        assert!(r.len() <= 4);
    }
    assert_eq!(r.len(), 4);
    assert_eq!(r.capacity(), 4);
    // A zero capacity still keeps one entry.
    assert_eq!(TransactionRing::new(0).capacity(), 1);
}

#[test]
fn renders_one_line_per_entry_relative_to_the_first() {
    let mut r = TransactionRing::new(8);
    r.push(entry(1000, "get"));
    r.push(RingEntry {
        outcome: RingOutcome::Err("timeout"),
        ..entry(1250, "set")
    });
    assert_eq!(r.render(), "+0 get d ok 3\n+250 set d timeout 3\n");
}
