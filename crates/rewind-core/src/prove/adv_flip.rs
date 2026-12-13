//! Adversarial tests for `extract_flipped_order` (F-PROOF-06, audit A4:P06): a flipped order is reported only for
//! two stable operation occurrences present in both twins whose relative order really inverted.

use super::tests::make_event;
use super::*;
use std::time::{Duration, Instant};

fn ev(step: u64, tid: &str, kind: EventKind, op: &str, loc: &str, res: &str) -> CanonicalEvent {
    make_event(step, tid, kind, op, loc, res)
}

fn with_detail(mut e: CanonicalEvent, detail: &str) -> CanonicalEvent {
    e.detail = detail.to_string();
    e
}

/// Identical `B,A,B` tails in both twins contain no inversion; first-occurrence matching invented (A, B).
#[test]
fn adv_flip_identical_bab_tails_are_not_a_flip() {
    let trace = vec![
        ev(0, "T0", EventKind::RunStart, "start", "", ""),
        ev(1, "B", EventKind::MemWrite, "write", "b.py:1", "r"),
        ev(2, "A", EventKind::MemWrite, "write", "a.py:1", "r"),
        ev(3, "B", EventKind::MemWrite, "write", "b.py:1", "r"),
    ];
    let pass = trace.clone();
    let fail = trace;
    let got = extract_flipped_order(&pass, &fail, 1, pass.get(1), fail.get(1));
    assert_eq!(got, None, "identical traces must not yield a flipped order: {got:?}");
}

/// No resource shared around the pivot: no pair may be fabricated from the pivot events (no "scheduler").
#[test]
fn adv_flip_no_shared_resource_is_none_not_scheduler() {
    let pass = vec![
        ev(0, "T0", EventKind::RunStart, "start", "", ""),
        ev(1, "T1", EventKind::Step, "step", "p.py:3", ""),
        ev(2, "T0", EventKind::Step, "step", "p.py:9", ""),
        ev(3, "T1", EventKind::MemWrite, "write", "p.py:4", "only_in_pass"),
    ];
    let fail = vec![
        ev(0, "T0", EventKind::RunStart, "start", "", ""),
        ev(1, "T0", EventKind::Step, "step", "p.py:9", ""),
        ev(2, "T1", EventKind::Step, "step", "p.py:3", ""),
        ev(3, "T0", EventKind::MemWrite, "write", "p.py:10", "only_in_fail"),
    ];
    let got = extract_flipped_order(&pass, &fail, 1, pass.get(1), fail.get(1));
    assert_eq!(got, None, "no shared resource must give None: {got:?}");
}

/// Genuine lost update: the (T2 read, T1 write) pair on `counter` is the inversion.
#[test]
fn adv_flip_lost_update_reports_read_write_inversion() {
    let fail = vec![
        ev(0, "T0", EventKind::RunStart, "start", "", ""),
        ev(1, "T1", EventKind::MemRead, "read", "c.py:10", "counter"),
        ev(2, "T2", EventKind::MemRead, "read", "c.py:10", "counter"),
        ev(3, "T1", EventKind::MemWrite, "write", "c.py:11", "counter"),
        ev(4, "T2", EventKind::MemWrite, "write", "c.py:11", "counter"),
    ];
    let pass = vec![
        ev(0, "T0", EventKind::RunStart, "start", "", ""),
        ev(1, "T1", EventKind::MemRead, "read", "c.py:10", "counter"),
        ev(2, "T1", EventKind::MemWrite, "write", "c.py:11", "counter"),
        ev(3, "T2", EventKind::MemRead, "read", "c.py:10", "counter"),
        ev(4, "T2", EventKind::MemWrite, "write", "c.py:11", "counter"),
    ];
    let got = extract_flipped_order(&pass, &fail, 1, pass.get(2), fail.get(2)).expect("real inversion");
    assert_eq!(got.shared_resource, "counter");
    assert_eq!(got.first_event, format_event_summary(&fail[2]));
    assert_eq!(got.second_event, format_event_summary(&fail[3]));
}

/// Two reads in swapped order do not conflict and are not a flip.
#[test]
fn adv_flip_swapped_reads_are_not_a_flip() {
    let fail = vec![
        ev(0, "T0", EventKind::RunStart, "start", "", ""),
        ev(1, "T1", EventKind::MemRead, "read", "r.py:1", "x"),
        ev(2, "T2", EventKind::MemRead, "read", "r.py:2", "x"),
    ];
    let pass = vec![
        ev(0, "T0", EventKind::RunStart, "start", "", ""),
        ev(1, "T2", EventKind::MemRead, "read", "r.py:2", "x"),
        ev(2, "T1", EventKind::MemRead, "read", "r.py:1", "x"),
    ];
    let got = extract_flipped_order(&pass, &fail, 1, pass.get(1), fail.get(1));
    assert_eq!(got, None, "read/read reorder is not a conflict: {got:?}");
}

/// Loop iterations: the same (tid, op, loc, res) occurs three times per thread; only the third iteration is swapped.
/// Occurrences must be matched by ordinal, so the reported pair is (A iter 3, B iter 3).
#[test]
fn adv_flip_repeated_iterations_matched_by_ordinal() {
    let w = |step: u64, tid: &str, iter: u32| {
        with_detail(ev(step, tid, EventKind::MemWrite, "write", "loop.py:7", "x"), &format!("iter={iter}"))
    };
    let mut fail = vec![ev(0, "T0", EventKind::RunStart, "start", "", "")];
    let mut pass = fail.clone();
    // fail: A1 B1 A2 B2 A3 B3 ; pass: A1 B1 A2 B2 B3 A3
    for (i, (tid, iter)) in [("A", 1), ("B", 1), ("A", 2), ("B", 2), ("A", 3), ("B", 3)].iter().enumerate() {
        fail.push(w(i as u64 + 1, tid, *iter));
    }
    for (i, (tid, iter)) in [("A", 1), ("B", 1), ("A", 2), ("B", 2), ("B", 3), ("A", 3)].iter().enumerate() {
        pass.push(w(i as u64 + 1, tid, *iter));
    }
    let got = extract_flipped_order(&pass, &fail, 1, pass.get(1), fail.get(1)).expect("third iteration flipped");
    assert_eq!(got.shared_resource, "x");
    assert_eq!(got.first_event, format_event_summary(&fail[5]), "got {got:?}");
    assert_eq!(got.second_event, format_event_summary(&fail[6]), "got {got:?}");
    assert!(got.first_event.contains("iter=3") && got.second_event.contains("iter=3"));
}

/// A 20,000-event tail on one resource (identical in both twins) finishes quickly thanks to the bounded window.
#[test]
fn adv_flip_large_tail_is_bounded() {
    let mut trace = vec![ev(0, "T0", EventKind::RunStart, "start", "", "")];
    for i in 0..20_000u64 {
        let tid = if i % 2 == 0 { "T1" } else { "T2" };
        trace.push(ev(i + 1, tid, EventKind::MemWrite, "write", "big.py:3", "hot"));
    }
    let pass = trace.clone();
    let fail = trace;
    let started = Instant::now();
    let got = extract_flipped_order(&pass, &fail, 1, pass.get(1), fail.get(1));
    let elapsed = started.elapsed();
    assert_eq!(got, None, "identical large traces must not yield a flip: {got:?}");
    assert!(elapsed < Duration::from_secs(2), "extract_flipped_order took {elapsed:?}");
}
