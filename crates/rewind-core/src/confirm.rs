//! Targeted schedule confirmation for candidate data races and lock cycles.

use crate::evidence::{is_evidence_eligible, EvidenceRole};
use crate::prng::derive_seed;
use crate::runner::{
    execute_single_run, load_recorded_launch_policy, LaunchPolicyRefAdapter, RecordedLaunchPolicy,
    RunMode, RunRequest, WorkerAdapter,
};
use crate::schema::{
    classify_outcome, CanonicalEvent, EventKind, OutcomeClass, RunRecord, StrategyKind,
    DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use crate::store::RunStore;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const CONFIRM_STRATEGIES: &[StrategyKind] = &[
    StrategyKind::Starve,
    StrategyKind::Conflict,
    StrategyKind::Wakeup,
    StrategyKind::PctSync,
    StrategyKind::Pct,
];

/// Classification of a concurrency bug candidate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    DataRace,
    LockCycle,
}

/// Pair of conflicting concurrent access or lock-acquisition endpoints.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidatePair {
    pub id: String,
    pub kind: CandidateKind,
    pub resource: String,
    pub tid_a: String,
    pub op_a: String,
    pub loc_a: String,
    pub step_a: u64,
    pub tid_b: String,
    pub op_b: String,
    pub loc_b: String,
    pub step_b: u64,
}

/// Confirmation outcome for a candidate pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmStatus {
    Confirmed,
    Benign,
    Inconclusive,
}

/// Confirmation details for a single candidate pair.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmedCandidate {
    pub candidate: CandidatePair,
    pub status: ConfirmStatus,
    pub observed_a_before_b: bool,
    pub observed_b_before_a: bool,
    pub attempts: usize,
    pub failing_run_id: Option<String>,
    pub failure_kind: Option<String>,
    pub failure_message: Option<String>,
}

/// Aggregate confirmation report for all candidates extracted from a parent run.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmReport {
    pub parent_run_id: String,
    pub total_candidates: usize,
    pub confirmed_count: usize,
    pub benign_count: usize,
    #[serde(default)]
    pub inconclusive_count: usize,
    pub total_attempts: usize,
    pub candidates: Vec<ConfirmedCandidate>,
    pub failing_run_ids: Vec<String>,
}

fn find_matching_step(
    events: &[CanonicalEvent],
    tid: &str,
    loc: &str,
    res: &str,
    max_step: u64,
    is_lock: bool,
) -> u64 {
    let matches_kind = |k: EventKind| {
        if is_lock {
            matches!(
                k,
                EventKind::SyncAcquire | EventKind::SyncTry | EventKind::SyncBlock
            )
        } else {
            matches!(k, EventKind::MemRead | EventKind::MemWrite)
        }
    };

    if !loc.is_empty() {
        if let Some(ev) = events
            .iter()
            .rev()
            .find(|e| e.step <= max_step && e.tid == tid && e.loc == loc && matches_kind(e.kind))
        {
            return ev.step;
        }
        if let Some(ev) = events
            .iter()
            .rev()
            .find(|e| e.step <= max_step && e.tid == tid && e.loc == loc)
        {
            return ev.step;
        }
    }

    if !res.is_empty() {
        if let Some(ev) = events
            .iter()
            .rev()
            .find(|e| e.step <= max_step && e.tid == tid && e.res == res && matches_kind(e.kind))
        {
            return ev.step;
        }
    }

    max_step.max(1)
}

fn split_op_at_loc(token: &str) -> (String, String) {
    if let Some((op, loc)) = token.split_once('@') {
        (op.trim().to_string(), loc.trim().to_string())
    } else {
        (token.trim().to_string(), String::new())
    }
}

fn canonicalize_pair(
    kind: CandidateKind,
    resource: String,
    ep1: (String, String, String, u64),
    ep2: (String, String, String, u64),
) -> CandidatePair {
    let (a, b) = if (ep1.3, &ep1.0, &ep1.2) <= (ep2.3, &ep2.0, &ep2.2) {
        (ep1, ep2)
    } else {
        (ep2, ep1)
    };
    let (k1, k2) = if (&a.0, &a.2) <= (&b.0, &b.2) {
        ((&a.0, &a.2), (&b.0, &b.2))
    } else {
        ((&b.0, &b.2), (&a.0, &a.2))
    };
    let prefix = match kind {
        CandidateKind::DataRace => "data_race",
        CandidateKind::LockCycle => "lock_cycle",
    };
    let id = format!("{prefix}:{resource}:{}@{}|{}@{}", k1.0, k1.1, k2.0, k2.1);

    CandidatePair {
        id,
        kind,
        resource,
        tid_a: a.0,
        op_a: a.1,
        loc_a: a.2,
        step_a: a.3,
        tid_b: b.0,
        op_b: b.1,
        loc_b: b.2,
        step_b: b.3,
    }
}

/// Parse Java or Python `diag.data_race` events:
/// - Python: `detail = "threads=T0,T1 prev=WRITE@a.py:10 curr=READ@a.py:20"`
/// - Java:   `detail = "T1 WRITE@Foo.java:20 vs T0 READ@Foo.java:10"`
fn parse_diag_data_race(ev: &CanonicalEvent, events: &[CanonicalEvent]) -> Option<CandidatePair> {
    let detail = ev.detail.trim();
    if detail.is_empty() {
        return None;
    }

    let (tid1, op1, loc1, tid2, op2, loc2) = if detail.contains("threads=") {
        let mut threads_part = None;
        let mut prev_part = None;
        let mut curr_part = None;
        for tok in detail.split_whitespace() {
            if let Some(rest) = tok.strip_prefix("threads=") {
                threads_part = Some(rest);
            } else if let Some(rest) = tok.strip_prefix("prev=") {
                prev_part = Some(rest);
            } else if let Some(rest) = tok.strip_prefix("curr=") {
                curr_part = Some(rest);
            }
        }
        let (t1, t2) = threads_part?.split_once(',')?;
        let (o1, l1) = split_op_at_loc(prev_part?);
        let (o2, l2) = split_op_at_loc(curr_part?);
        (
            t1.trim().to_string(),
            o1,
            l1,
            t2.trim().to_string(),
            o2,
            l2,
        )
    } else if let Some((lhs, rhs)) = detail.split_once(" vs ") {
        let (t1, rest1) = lhs.trim().split_once(' ')?;
        let (t2, rest2) = rhs.trim().split_once(' ')?;
        let (o1, l1) = split_op_at_loc(rest1);
        let (o2, l2) = split_op_at_loc(rest2);
        (
            t1.trim().to_string(),
            o1,
            l1,
            t2.trim().to_string(),
            o2,
            l2,
        )
    } else {
        return None;
    };

    if tid1 == tid2 || tid1.is_empty() || tid2.is_empty() {
        return None;
    }

    let step1 = find_matching_step(events, &tid1, &loc1, &ev.res, ev.step, false);
    let step2 = find_matching_step(events, &tid2, &loc2, &ev.res, ev.step, false);

    Some(canonicalize_pair(
        CandidateKind::DataRace,
        ev.res.clone(),
        (tid1, op1, loc1, step1),
        (tid2, op2, loc2, step2),
    ))
}

/// Parse Java or Python `diag.lock_cycle` events:
/// - Python: `detail = "L1->L2(T0@a.py:10); L2->L1(T1@a.py:20)"`
/// - Java:   `detail = "edges=[T0@Foo.java:10(L1->L2), T1@Foo.java:20(L2->L1)]"`
fn parse_diag_lock_cycle(ev: &CanonicalEvent, events: &[CanonicalEvent]) -> Option<CandidatePair> {
    let detail = ev.detail.trim();
    if detail.is_empty() {
        return None;
    }

    let mut parsed_edges: Vec<(String, String, String)> = Vec::new();
    if let Some(inner) = detail
        .strip_prefix("edges=[")
        .and_then(|s| s.strip_suffix(']'))
    {
        for part in inner.split(',') {
            let p = part.trim();
            if let Some((left, edge_paren)) = p.split_once('(') {
                let lock_edge = edge_paren.trim_end_matches(')').trim().to_string();
                let (tid, loc) = if let Some((t, l)) = left.split_once('@') {
                    (t.trim().to_string(), l.trim().to_string())
                } else {
                    (left.trim().to_string(), String::new())
                };
                if !tid.is_empty() {
                    parsed_edges.push((tid, lock_edge, loc));
                }
            }
        }
    } else {
        for part in detail.split(';') {
            let p = part.trim();
            if let Some((lock_edge, rest)) = p.split_once('(') {
                let inner = rest.trim_end_matches(')').trim();
                let (tid, loc) = if let Some((t, l)) = inner.split_once('@') {
                    (t.trim().to_string(), l.trim().to_string())
                } else {
                    (inner.to_string(), String::new())
                };
                if !tid.is_empty() {
                    parsed_edges.push((tid, lock_edge.trim().to_string(), loc));
                }
            }
        }
    }

    if parsed_edges.len() < 2 {
        return None;
    }

    let first = &parsed_edges[0];
    let second = parsed_edges.iter().find(|e| e.0 != first.0)?;

    let first_lock = first
        .1
        .split("->")
        .nth(1)
        .unwrap_or(&first.1)
        .trim()
        .to_string();
    let second_lock = second
        .1
        .split("->")
        .nth(1)
        .unwrap_or(&second.1)
        .trim()
        .to_string();

    let step1 = find_matching_step(events, &first.0, &first.2, &first_lock, ev.step, true);
    let step2 = find_matching_step(events, &second.0, &second.2, &second_lock, ev.step, true);

    Some(canonicalize_pair(
        CandidateKind::LockCycle,
        ev.res.clone(),
        (first.0.clone(), first.1.clone(), first.2.clone(), step1),
        (second.0.clone(), second.1.clone(), second.2.clone(), step2),
    ))
}

fn extract_deadlock_candidate(
    run_record: &RunRecord,
    events: &[CanonicalEvent],
) -> Option<CandidatePair> {
    let dl = run_record.failure.as_ref()?.deadlock.as_ref()?;
    if dl.cycle.len() < 2 {
        return None;
    }
    let e0 = &dl.cycle[0];
    let e1 = dl.cycle.iter().find(|e| e.thread != e0.thread)?;
    let max_step = run_record.failure.as_ref()?.step.unwrap_or(run_record.steps).max(1);

    let find_loc_step = |tid: &str, waits_for: &str| -> (String, u64) {
        if let Some(ev) = events.iter().rev().find(|ev| {
            ev.tid == tid
                && matches!(
                    ev.kind,
                    EventKind::SyncBlock | EventKind::SyncTry | EventKind::SyncAcquire
                )
                && (waits_for.is_empty() || ev.res == waits_for)
        }) {
            (ev.loc.clone(), ev.step)
        } else {
            (String::new(), max_step)
        }
    };

    let (loc0, step0) = find_loc_step(&e0.thread, &e0.waits_for);
    let (loc1, step1) = find_loc_step(&e1.thread, &e1.waits_for);
    let mut locks: Vec<String> = dl.cycle.iter().map(|e| e.waits_for.clone()).collect();
    if let Some(first) = locks.first().cloned() {
        locks.push(first);
    }
    let resource = locks.join("->");

    Some(canonicalize_pair(
        CandidateKind::LockCycle,
        resource,
        (e0.thread.clone(), format!("wait:{}", e0.waits_for), loc0, step0),
        (e1.thread.clone(), format!("wait:{}", e1.waits_for), loc1, step1),
    ))
}

#[derive(Clone)]
struct MemObs {
    tid: String,
    is_write: bool,
    loc: String,
    step: u64,
    locks: BTreeSet<String>,
}

fn infer_raw_data_races(events: &[CanonicalEvent]) -> Vec<CandidatePair> {
    let mut held_locks: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut spawn_step_by_tid: BTreeMap<String, u64> = BTreeMap::new();
    let mut obs_by_res: BTreeMap<String, Vec<MemObs>> = BTreeMap::new();
    let mut out = Vec::new();
    let mut seen_keys: BTreeSet<(String, String, String)> = BTreeSet::new();

    for ev in events {
        match ev.kind {
            EventKind::ThreadCreate => {
                if !ev.res.is_empty() {
                    spawn_step_by_tid.insert(ev.res.clone(), ev.step);
                }
            }
            EventKind::SyncAcquire => {
                if !ev.tid.is_empty() && !ev.res.is_empty() {
                    held_locks
                        .entry(ev.tid.clone())
                        .or_default()
                        .push(ev.res.clone());
                }
            }
            EventKind::SyncRelease => {
                if !ev.tid.is_empty() && !ev.res.is_empty() {
                    if let Some(stack) = held_locks.get_mut(&ev.tid) {
                        if let Some(pos) = stack.iter().rposition(|l| l == &ev.res) {
                            stack.remove(pos);
                        }
                    }
                }
            }
            EventKind::MemRead | EventKind::MemWrite => {
                if ev.tid.is_empty() || ev.res.is_empty() {
                    continue;
                }
                let is_write = ev.kind == EventKind::MemWrite;
                let locks: BTreeSet<String> = held_locks
                    .get(&ev.tid)
                    .map(|v| v.iter().cloned().collect())
                    .unwrap_or_default();

                let prevs = obs_by_res.entry(ev.res.clone()).or_default();
                for prev in prevs.iter() {
                    if prev.tid == ev.tid {
                        continue;
                    }
                    if !is_write && !prev.is_write {
                        continue;
                    }
                    if !locks.is_disjoint(&prev.locks) {
                        continue;
                    }
                    // Pre-spawn initialization on parent happens-before child ThreadStart.
                    if let Some(&sp) = spawn_step_by_tid.get(&ev.tid) {
                        if prev.step < sp {
                            continue;
                        }
                    }
                    if let Some(&sp) = spawn_step_by_tid.get(&prev.tid) {
                        if ev.step < sp {
                            continue;
                        }
                    }

                    let (l1, l2) = if prev.loc <= ev.loc {
                        (prev.loc.clone(), ev.loc.clone())
                    } else {
                        (ev.loc.clone(), prev.loc.clone())
                    };
                    if seen_keys.insert((ev.res.clone(), l1, l2)) {
                        let prev_op = if prev.is_write { "WRITE" } else { "READ" };
                        let curr_op = if is_write { "WRITE" } else { "READ" };
                        out.push(canonicalize_pair(
                            CandidateKind::DataRace,
                            ev.res.clone(),
                            (prev.tid.clone(), prev_op.to_string(), prev.loc.clone(), prev.step),
                            (ev.tid.clone(), curr_op.to_string(), ev.loc.clone(), ev.step),
                        ));
                    }
                }

                prevs.push(MemObs {
                    tid: ev.tid.clone(),
                    is_write,
                    loc: ev.loc.clone(),
                    step: ev.step,
                    locks,
                });
            }
            _ => {}
        }
    }

    out
}

#[derive(Clone)]
struct LockEdgeObs {
    tid: String,
    loc: String,
    step: u64,
    gates: BTreeSet<String>,
}

fn infer_goodlock_cycles(events: &[CanonicalEvent]) -> Vec<CandidatePair> {
    let mut held_locks: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut edges: BTreeMap<(String, String), Vec<LockEdgeObs>> = BTreeMap::new();

    for ev in events {
        match ev.kind {
            EventKind::SyncAcquire => {
                if ev.tid.is_empty() || ev.res.is_empty() {
                    continue;
                }
                let stack = held_locks.entry(ev.tid.clone()).or_default();
                for (idx, held) in stack.iter().enumerate() {
                    if held == &ev.res {
                        continue;
                    }
                    let gates: BTreeSet<String> = stack[..idx].iter().cloned().collect();
                    edges
                        .entry((held.clone(), ev.res.clone()))
                        .or_default()
                        .push(LockEdgeObs {
                            tid: ev.tid.clone(),
                            loc: ev.loc.clone(),
                            step: ev.step,
                            gates,
                        });
                }
                stack.push(ev.res.clone());
            }
            EventKind::SyncRelease => {
                if ev.tid.is_empty() || ev.res.is_empty() {
                    continue;
                }
                if let Some(stack) = held_locks.get_mut(&ev.tid) {
                    if let Some(pos) = stack.iter().rposition(|l| l == &ev.res) {
                        stack.remove(pos);
                    }
                }
            }
            _ => {}
        }
    }

    let mut seen_pairs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut out = Vec::new();
    for ((l1, l2), forward_obs) in &edges {
        if l1 >= l2 {
            continue;
        }
        let Some(reverse_obs) = edges.get(&(l2.clone(), l1.clone())) else {
            continue;
        };
        for f in forward_obs {
            for r in reverse_obs {
                if f.tid == r.tid || !f.gates.is_disjoint(&r.gates) {
                    continue;
                }
                if seen_pairs.insert((l1.clone(), l2.clone())) {
                    let res = format!("{l1}->{l2}->{l1}");
                    out.push(canonicalize_pair(
                        CandidateKind::LockCycle,
                        res,
                        (f.tid.clone(), format!("{l1}->{l2}"), f.loc.clone(), f.step),
                        (r.tid.clone(), format!("{l2}->{l1}"), r.loc.clone(), r.step),
                    ));
                }
            }
        }
    }

    out
}

fn lock_cycle_key(cand: &CandidatePair) -> (BTreeSet<String>, String, String) {
    let locks = normalize_lock_resources(&cand.resource);
    let (t1, t2) = if cand.tid_a <= cand.tid_b {
        (cand.tid_a.clone(), cand.tid_b.clone())
    } else {
        (cand.tid_b.clone(), cand.tid_a.clone())
    };
    (locks, t1, t2)
}

fn record_candidate(
    candidates: &mut Vec<CandidatePair>,
    seen_ids: &mut BTreeSet<String>,
    seen_race_res_locs: &mut BTreeSet<(String, String, String)>,
    seen_lock_cycles: &mut BTreeSet<(BTreeSet<String>, String, String)>,
    cand: CandidatePair,
) {
    if seen_ids.insert(cand.id.clone()) {
        match cand.kind {
            CandidateKind::DataRace => {
                let (l1, l2) = if cand.loc_a <= cand.loc_b {
                    (cand.loc_a.clone(), cand.loc_b.clone())
                } else {
                    (cand.loc_b.clone(), cand.loc_a.clone())
                };
                seen_race_res_locs.insert((cand.resource.clone(), l1, l2));
            }
            CandidateKind::LockCycle => {
                seen_lock_cycles.insert(lock_cycle_key(&cand));
            }
        }
        candidates.push(cand);
    }
}

/// Extract data-race and lock-cycle candidates from diagnostics, failure metadata, and raw events.
pub fn extract_candidates(run_record: &RunRecord, events: &[CanonicalEvent]) -> Vec<CandidatePair> {
    let mut candidates = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut seen_race_res_locs: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut seen_lock_cycles: BTreeSet<(BTreeSet<String>, String, String)> = BTreeSet::new();

    for ev in events {
        if ev.kind == EventKind::Step && ev.op == "diag.data_race" {
            if let Some(cand) = parse_diag_data_race(ev, events) {
                record_candidate(
                    &mut candidates,
                    &mut seen_ids,
                    &mut seen_race_res_locs,
                    &mut seen_lock_cycles,
                    cand,
                );
            }
        } else if ev.kind == EventKind::Step && ev.op == "diag.lock_cycle" {
            if let Some(cand) = parse_diag_lock_cycle(ev, events) {
                record_candidate(
                    &mut candidates,
                    &mut seen_ids,
                    &mut seen_race_res_locs,
                    &mut seen_lock_cycles,
                    cand,
                );
            }
        }
    }

    if let Some(dl_cand) = extract_deadlock_candidate(run_record, events) {
        if !seen_lock_cycles.contains(&lock_cycle_key(&dl_cand)) {
            record_candidate(
                &mut candidates,
                &mut seen_ids,
                &mut seen_race_res_locs,
                &mut seen_lock_cycles,
                dl_cand,
            );
        }
    }

    for raw_race in infer_raw_data_races(events) {
        let (l1, l2) = if raw_race.loc_a <= raw_race.loc_b {
            (raw_race.loc_a.clone(), raw_race.loc_b.clone())
        } else {
            (raw_race.loc_b.clone(), raw_race.loc_a.clone())
        };
        if !seen_race_res_locs.contains(&(raw_race.resource.clone(), l1, l2)) {
            record_candidate(
                &mut candidates,
                &mut seen_ids,
                &mut seen_race_res_locs,
                &mut seen_lock_cycles,
                raw_race,
            );
        }
    }

    for raw_cycle in infer_goodlock_cycles(events) {
        if !seen_lock_cycles.contains(&lock_cycle_key(&raw_cycle)) {
            record_candidate(
                &mut candidates,
                &mut seen_ids,
                &mut seen_race_res_locs,
                &mut seen_lock_cycles,
                raw_cycle,
            );
        }
    }

    candidates.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.step_a.min(a.step_b).cmp(&b.step_a.min(b.step_b)))
            .then_with(|| a.id.cmp(&b.id))
    });
    candidates
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ObservedOrder {
    ABeforeB,
    BBeforeA,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum MemAccessKind {
    Read,
    Write,
}

fn classify_mem_op_name(op: &str) -> Option<MemAccessKind> {
    let lower = op.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if matches!(
        lower.as_str(),
        "read"
            | "mem_read"
            | "mem.read"
            | "load"
            | "getfield"
            | "getstatic"
            | "array_load"
            | "field_read"
            | "volatile_read"
            | "atomic_read"
    ) {
        return Some(MemAccessKind::Read);
    }
    if matches!(
        lower.as_str(),
        "write"
            | "mem_write"
            | "mem.write"
            | "store"
            | "putfield"
            | "putstatic"
            | "array_store"
            | "field_write"
            | "volatile_write"
            | "atomic_write"
    ) {
        return Some(MemAccessKind::Write);
    }
    None
}

fn event_matches_mem_op(e: &CanonicalEvent, expected_op: &str) -> bool {
    if !matches!(e.kind, EventKind::MemRead | EventKind::MemWrite) {
        return false;
    }
    let trimmed = expected_op.trim();
    if trimmed.is_empty() {
        return true;
    }
    let ev_kind_access = match e.kind {
        EventKind::MemRead => MemAccessKind::Read,
        EventKind::MemWrite => MemAccessKind::Write,
        _ => return false,
    };
    if let Some(expected_access) = classify_mem_op_name(trimmed) {
        if ev_kind_access != expected_access {
            return false;
        }
        if let Some(actual_access) = classify_mem_op_name(&e.op) {
            return actual_access == expected_access;
        }
        return true;
    }
    e.op.trim().eq_ignore_ascii_case(trimmed)
}

fn normalize_lock_resources(raw: &str) -> BTreeSet<String> {
    raw.split("<->")
        .flat_map(|part| part.split("->"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn find_endpoint_pos(
    events: &[CanonicalEvent],
    kind: CandidateKind,
    resource: &str,
    tid: &str,
    loc: &str,
    expected_op: &str,
) -> Option<usize> {
    if tid.trim().is_empty() {
        return None;
    }
    match kind {
        CandidateKind::DataRace => {
            if resource.trim().is_empty() {
                return None;
            }
            events.iter().position(|e| {
                e.tid == tid
                    && e.res == resource
                    && (loc.is_empty() || e.loc == loc)
                    && event_matches_mem_op(e, expected_op)
            })
        }
        CandidateKind::LockCycle => {
            let expected_locks = normalize_lock_resources(resource);
            if expected_locks.is_empty() {
                return None;
            }
            events.iter().position(|e| {
                if e.tid != tid
                    || !matches!(
                        e.kind,
                        EventKind::SyncAcquire | EventKind::SyncTry | EventKind::SyncBlock
                    )
                    || (!loc.is_empty() && e.loc != loc)
                {
                    return false;
                }
                let actual_locks = normalize_lock_resources(&e.res);
                if actual_locks.is_empty() {
                    return false;
                }
                if e.res.contains("->") || e.res.contains("<->") {
                    actual_locks == expected_locks
                } else {
                    actual_locks.is_subset(&expected_locks)
                }
            })
        }
    }
}

fn observed_order(events: &[CanonicalEvent], cand: &CandidatePair) -> Option<ObservedOrder> {
    let pos_a = find_endpoint_pos(
        events,
        cand.kind,
        &cand.resource,
        &cand.tid_a,
        &cand.loc_a,
        &cand.op_a,
    )?;
    let pos_b = find_endpoint_pos(
        events,
        cand.kind,
        &cand.resource,
        &cand.tid_b,
        &cand.loc_b,
        &cand.op_b,
    )?;
    if cand.kind == CandidateKind::LockCycle {
        let expected_locks = normalize_lock_resources(&cand.resource);
        let locks_a = normalize_lock_resources(&events[pos_a].res);
        let locks_b = normalize_lock_resources(&events[pos_b].res);
        let mut endpoint_locks = locks_a;
        endpoint_locks.extend(locks_b);
        if expected_locks.len() <= 2 {
            if endpoint_locks != expected_locks {
                return None;
            }
        } else {
            let mut trace_locks = BTreeSet::new();
            for ev in events.iter().filter(|e| {
                matches!(
                    e.kind,
                    EventKind::SyncAcquire | EventKind::SyncTry | EventKind::SyncBlock
                )
            }) {
                for lock in normalize_lock_resources(&ev.res) {
                    if expected_locks.contains(&lock) {
                        trace_locks.insert(lock);
                    }
                }
            }
            if trace_locks != expected_locks {
                return None;
            }
        }
    }
    if pos_a < pos_b {
        Some(ObservedOrder::ABeforeB)
    } else if pos_b < pos_a {
        Some(ObservedOrder::BBeforeA)
    } else {
        None
    }
}

fn build_fork_request(
    parent: &RunRecord,
    parent_dir: &Path,
    from_step: u64,
    strategy: StrategyKind,
    seed: u64,
    conflict_sites: Vec<String>,
    policy: &RecordedLaunchPolicy,
) -> RunRequest {
    let granularity = if parent.granularity.is_empty() {
        "full".to_string()
    } else {
        parent.granularity.clone()
    };
    let virtual_cpus = if parent.virtual_cpus == 0 {
        DEFAULT_VIRTUAL_CPUS
    } else {
        parent.virtual_cpus
    };
    let timezone = if parent.timezone.is_empty() {
        DEFAULT_TIMEZONE.to_string()
    } else {
        parent.timezone.clone()
    };
    let locale = if parent.locale.is_empty() {
        DEFAULT_LOCALE.to_string()
    } else {
        parent.locale.clone()
    };
    let mut merged_sites = BTreeSet::new();
    for s in &policy.conflict_sites {
        if !s.is_empty() {
            merged_sites.insert(s.clone());
        }
    }
    for s in conflict_sites {
        if !s.is_empty() {
            merged_sites.insert(s);
        }
    }
    let target_kind = policy
        .target_kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| parent.target_kind())
        .unwrap_or_default()
        .to_string();
    let preempt_on = policy
        .preempt_on
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| parent.preempt_on())
        .unwrap_or_default()
        .to_string();

    RunRequest {
        runtime: parent.runtime,
        target: parent.target.clone(),
        mode: RunMode::Fork {
            parent_run_id: parent.run_id.clone(),
            parent_dir: parent_dir.to_path_buf(),
            from_step,
        },
        strategy,
        seed,
        depth: parent.depth.max(2),
        max_steps: parent.max_steps,
        timeout_virtual_ns: parent.timeout_virtual_ns,
        debug: false,
        inputs_hash: parent.inputs_hash.clone(),
        runtime_version: parent.runtime_version.clone(),
        unmanaged_block_ms: policy.unmanaged_block_ms.unwrap_or(2000),
        target_kind,
        preempt_on,
        detect_external_io: parent.detect_external_io,
        fail_on_external_io: parent.fail_on_external_io,
        fault_inject: parent.fault_inject.clone(),
        granularity,
        virtual_cpus,
        timezone,
        locale,
        perturbations: {
            let mut p = parent.perturbations.clone();
            if p.clock_epoch_ms.is_none() {
                p.clock_epoch_ms = policy.clock_epoch_ms;
            }
            p
        },
        pct_horizon: policy.pct_horizon,
        conflict_sites: merged_sites.into_iter().collect(),
        first_concurrent_step: policy.first_concurrent_step,
        last_concurrent_step: policy.last_concurrent_step,
        pass_fast: false,
        no_cache: true,
        wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: policy.port_isolation,
        port_range_base: policy.port_range_base,
        port_range_size: policy.port_range_size,
        netns: policy.netns,
        snapshot: crate::snapshot::SnapshotRunConfig::default(),
        no_warm_pool: policy.no_warm_pool || policy.netns,
    }
}

/// Actively confirm or refute candidate races and lock cycles via targeted schedule forks.
pub fn execute_confirm(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    parent: &RunRecord,
    parent_dir: &Path,
    attempts_per_order: usize,
) -> Result<ConfirmReport> {
    execute_confirm_with_policy(store, adapter, parent, parent_dir, attempts_per_order, None)
}

/// [`execute_confirm`] with an optional caller-supplied [`RecordedLaunchPolicy`] (for example,
/// when CLI resolution supplies `target_kind`/`preempt_on`/isolation settings).
pub fn execute_confirm_with_policy(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    parent: &RunRecord,
    parent_dir: &Path,
    attempts_per_order: usize,
    launch_policy: Option<RecordedLaunchPolicy>,
) -> Result<ConfirmReport> {
    let effective_policy =
        launch_policy.unwrap_or_else(|| load_recorded_launch_policy(parent, Some(parent_dir)));
    let policy_adapter;
    let effective_adapter: &dyn WorkerAdapter =
        if effective_policy.empty_home || effective_policy.empty_path {
            policy_adapter = LaunchPolicyRefAdapter::new(adapter, effective_policy.clone());
            &policy_adapter
        } else {
            adapter
        };
    let (parent_events, _) = store.read_run_events(parent_dir)?;
    let candidates = extract_candidates(parent, &parent_events);

    let mut confirmed_candidates = Vec::with_capacity(candidates.len());
    let mut confirmed_count = 0usize;
    let mut benign_count = 0usize;
    let mut inconclusive_count = 0usize;
    let mut total_attempts = 0usize;
    let mut failing_run_ids = Vec::new();
    let parent_pass_eligible = is_evidence_eligible(parent, EvidenceRole::PassingTwin);

    for (cand_idx, cand) in candidates.into_iter().enumerate() {
        let mut observed_a_before_b = false;
        let mut observed_b_before_a = false;
        let mut passed_a_before_b = false;
        let mut passed_b_before_a = false;
        let mut failed_a_before_b = false;
        let mut failed_b_before_a = false;
        let mut fail_ab_run: Option<(String, Option<String>, Option<String>)> = None;
        let mut fail_ba_run: Option<(String, Option<String>, Option<String>)> = None;
        let mut saw_inconclusive = false;
        let mut inconclusive_kind: Option<String> = None;
        let mut inconclusive_message: Option<String> = None;

        if let Some(ord) = observed_order(&parent_events, &cand) {
            match ord {
                ObservedOrder::ABeforeB => {
                    observed_a_before_b = true;
                    if parent_pass_eligible {
                        passed_a_before_b = true;
                    }
                }
                ObservedOrder::BBeforeA => {
                    observed_b_before_a = true;
                    if parent_pass_eligible {
                        passed_b_before_a = true;
                    }
                }
            }
        }

        let from_step = cand.step_a.min(cand.step_b).saturating_sub(1);
        let mut sites_set = BTreeSet::new();
        for s in [&cand.resource, &cand.loc_a, &cand.loc_b] {
            if !s.is_empty() {
                sites_set.insert(s.clone());
            }
        }
        let conflict_sites: Vec<String> = sites_set.into_iter().collect();

        let mut attempts = 0usize;

        'orders: for target_order in [ObservedOrder::ABeforeB, ObservedOrder::BBeforeA] {
            let order_offset = match target_order {
                ObservedOrder::ABeforeB => 0usize,
                ObservedOrder::BBeforeA => attempts_per_order,
            };

            for i in 0..attempts_per_order {
                let strat_idx = (order_offset + i) % CONFIRM_STRATEGIES.len();
                let strategy = CONFIRM_STRATEGIES[strat_idx];
                let seed = derive_seed(
                    parent.seed ^ ((cand_idx as u64) << 16),
                    from_step,
                    order_offset + i,
                );
                let req = build_fork_request(
                    parent,
                    parent_dir,
                    from_step,
                    strategy,
                    seed,
                    conflict_sites.clone(),
                    &effective_policy,
                );

                let child_rec = execute_single_run(store, effective_adapter, &req)?;
                attempts += 1;
                total_attempts += 1;

                let child_ord = store
                    .resolve_run(&child_rec.run_id)
                    .ok()
                    .and_then(|(_, child_dir)| store.read_run_events(&child_dir).ok())
                    .and_then(|(child_events, _)| observed_order(&child_events, &cand));

                if let Some(ord) = child_ord {
                    match ord {
                        ObservedOrder::ABeforeB => observed_a_before_b = true,
                        ObservedOrder::BBeforeA => observed_b_before_a = true,
                    }
                }

                let outcome_class = classify_outcome(&child_rec);
                match outcome_class {
                    OutcomeClass::TargetPass
                        if is_evidence_eligible(&child_rec, EvidenceRole::PassingTwin) =>
                    {
                        match child_ord {
                            Some(ObservedOrder::ABeforeB) => {
                                passed_a_before_b = true;
                                if failed_a_before_b {
                                    saw_inconclusive = true;
                                    if inconclusive_kind.is_none() {
                                        inconclusive_kind =
                                            Some("unattributed_failure".to_string());
                                        inconclusive_message = Some(
                                            "target passed under an ordering that previously failed"
                                                .to_string(),
                                        );
                                    }
                                }
                            }
                            Some(ObservedOrder::BBeforeA) => {
                                passed_b_before_a = true;
                                if failed_b_before_a {
                                    saw_inconclusive = true;
                                    if inconclusive_kind.is_none() {
                                        inconclusive_kind =
                                            Some("unattributed_failure".to_string());
                                        inconclusive_message = Some(
                                            "target passed under an ordering that previously failed"
                                                .to_string(),
                                        );
                                    }
                                }
                            }
                            None => {
                                saw_inconclusive = true;
                                if inconclusive_kind.is_none() {
                                    inconclusive_kind = Some("ordering_not_observed".to_string());
                                    inconclusive_message = Some(
                                        "passing fork did not observe both candidate endpoints"
                                            .to_string(),
                                    );
                                }
                            }
                        }
                        let _ = store.delete_run(&child_rec.run_id);
                    }
                    OutcomeClass::TargetFailure
                        if is_evidence_eligible(&child_rec, EvidenceRole::FailingTwin) =>
                    {
                        let kind = child_rec.failure.as_ref().map(|f| f.kind.clone());
                        let msg = child_rec.failure.as_ref().map(|f| f.message.clone());
                        match child_ord {
                            Some(ObservedOrder::ABeforeB) => {
                                failed_a_before_b = true;
                                if fail_ab_run.is_none() {
                                    fail_ab_run = Some((child_rec.run_id.clone(), kind, msg));
                                } else {
                                    let _ = store.delete_run(&child_rec.run_id);
                                }
                                if passed_a_before_b {
                                    saw_inconclusive = true;
                                    if inconclusive_kind.is_none() {
                                        inconclusive_kind =
                                            Some("unattributed_failure".to_string());
                                        inconclusive_message = Some(
                                            "target failure occurred under an ordering that previously passed"
                                                .to_string(),
                                        );
                                    }
                                }
                            }
                            Some(ObservedOrder::BBeforeA) => {
                                failed_b_before_a = true;
                                if fail_ba_run.is_none() {
                                    fail_ba_run = Some((child_rec.run_id.clone(), kind, msg));
                                } else {
                                    let _ = store.delete_run(&child_rec.run_id);
                                }
                                if passed_b_before_a {
                                    saw_inconclusive = true;
                                    if inconclusive_kind.is_none() {
                                        inconclusive_kind =
                                            Some("unattributed_failure".to_string());
                                        inconclusive_message = Some(
                                            "target failure occurred under an ordering that previously passed"
                                                .to_string(),
                                        );
                                    }
                                }
                            }
                            None => {
                                saw_inconclusive = true;
                                if inconclusive_kind.is_none() {
                                    inconclusive_kind = Some("unattributed_failure".to_string());
                                    inconclusive_message = Some(msg.unwrap_or_else(|| {
                                        "target failure occurred without observing candidate ordering"
                                            .to_string()
                                    }));
                                }
                                let _ = store.delete_run(&child_rec.run_id);
                            }
                        }
                    }
                    OutcomeClass::TargetPass | OutcomeClass::TargetFailure => {
                        saw_inconclusive = true;
                        if inconclusive_kind.is_none() {
                            inconclusive_kind = Some("ineligible_evidence".to_string());
                            inconclusive_message = child_rec
                                .first_blocker
                                .as_ref()
                                .map(|b| b.message.clone())
                                .or_else(|| {
                                    child_rec.failure.as_ref().map(|f| f.message.clone())
                                })
                                .or_else(|| {
                                    Some(format!(
                                        "fork {outcome_class} is not evidence-eligible"
                                    ))
                                });
                        }
                        let _ = store.delete_run(&child_rec.run_id);
                    }
                    other => {
                        saw_inconclusive = true;
                        if inconclusive_kind.is_none() {
                            inconclusive_kind = Some(other.as_str().to_string());
                            inconclusive_message = child_rec
                                .failure
                                .as_ref()
                                .map(|f| f.message.clone())
                                .or_else(|| Some(format!("fork ended with {other}")));
                        }
                        let _ = store.delete_run(&child_rec.run_id);
                    }
                }

                let confirmed_ba_now = passed_a_before_b
                    && !failed_a_before_b
                    && failed_b_before_a
                    && !passed_b_before_a
                    && fail_ba_run.is_some();
                let confirmed_ab_now = passed_b_before_a
                    && !failed_b_before_a
                    && failed_a_before_b
                    && !passed_a_before_b
                    && fail_ab_run.is_some();
                if confirmed_ba_now || confirmed_ab_now {
                    break 'orders;
                }

                let target_satisfied = match target_order {
                    ObservedOrder::ABeforeB => observed_a_before_b,
                    ObservedOrder::BBeforeA => observed_b_before_a,
                };
                if target_satisfied && i + 1 >= attempts_per_order.min(2) {
                    break;
                }
            }
        }

        let confirmed_run =
            if passed_a_before_b && !failed_a_before_b && failed_b_before_a && !passed_b_before_a {
                fail_ba_run.take()
            } else if passed_b_before_a
                && !failed_b_before_a
                && failed_a_before_b
                && !passed_a_before_b
            {
                fail_ab_run.take()
            } else {
                None
            };
        if let Some((unused_id, _, _)) = fail_ab_run.take() {
            let _ = store.delete_run(&unused_id);
        }
        if let Some((unused_id, _, _)) = fail_ba_run.take() {
            let _ = store.delete_run(&unused_id);
        }

        let (status, failing_run_id, failure_kind, failure_message) =
            if let Some((fid, fk, fm)) = confirmed_run {
                confirmed_count += 1;
                failing_run_ids.push(fid.clone());
                (ConfirmStatus::Confirmed, Some(fid), fk, fm)
            } else if saw_inconclusive || failed_a_before_b || failed_b_before_a {
                inconclusive_count += 1;
                let fk = inconclusive_kind.or_else(|| Some("unattributed_failure".to_string()));
                let fm = inconclusive_message.or_else(|| {
                    Some(
                        "target failure could not be attributed to candidate ordering contrast"
                            .to_string(),
                    )
                });
                (ConfirmStatus::Inconclusive, None, fk, fm)
            } else if passed_a_before_b && passed_b_before_a {
                benign_count += 1;
                (ConfirmStatus::Benign, None, None, None)
            } else {
                inconclusive_count += 1;
                (
                    ConfirmStatus::Inconclusive,
                    None,
                    Some("ordering_not_exercised".to_string()),
                    Some(
                        "both candidate orderings (A-before-B and B-before-A) did not pass; ordering not exercised"
                            .to_string(),
                    ),
                )
            };

        confirmed_candidates.push(ConfirmedCandidate {
            candidate: cand,
            status,
            observed_a_before_b,
            observed_b_before_a,
            attempts,
            failing_run_id,
            failure_kind,
            failure_message,
        });
    }

    Ok(ConfirmReport {
        parent_run_id: parent.run_id.clone(),
        total_candidates: confirmed_candidates.len(),
        confirmed_count,
        benign_count,
        inconclusive_count,
        total_attempts,
        candidates: confirmed_candidates,
        failing_run_ids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::serialize_events;
    use crate::runner::WorkerCommand;
    use crate::schema::{DeadlockEdge, DeadlockInfo, FailureInfo, PerturbationConfig, RunStatus, RuntimeKind};
    use std::fs;
    use tempfile::tempdir;

    fn make_ev(
        step: u64,
        tid: &str,
        kind: EventKind,
        op: &str,
        loc: &str,
        res: &str,
        detail: &str,
    ) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t: step * 10,
            tid: tid.to_string(),
            kind,
            op: op.to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: detail.to_string(),
        }
    }

    fn dummy_parent_record(run_id: &str, status: RunStatus, failure: Option<FailureInfo>) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "AppTest#testRace".to_string(),
            command: vec!["java".to_string()],
            inputs_hash: "sha256:cafe".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 200,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps: 6,
            virtual_time_ns: 60,
            event_count: 6,
            event_hash: "sha256:00".to_string(),
            failure,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 5,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: None,
            target_name: None,
            target_entry: None,
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: None,
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: PerturbationConfig::default(),
        }
    }

    #[test]
    fn extract_candidates_parses_java_and_python_diag_plus_raw_events() {
        let events = vec![
            make_ev(0, "T0", EventKind::RunStart, "start", "", "", ""),
            make_ev(1, "T0", EventKind::ThreadCreate, "spawn", "Main.java:5", "T1", ""),
            make_ev(2, "T0", EventKind::MemWrite, "write", "Main.java:10", "count", ""),
            make_ev(3, "T1", EventKind::MemRead, "read", "Main.java:20", "count", ""),
            make_ev(
                4,
                "T1",
                EventKind::Step,
                "diag.data_race",
                "Main.java:20",
                "count",
                "T1 READ@Main.java:20 vs T0 WRITE@Main.java:10",
            ),
            make_ev(
                5,
                "T1",
                EventKind::Step,
                "diag.data_race",
                "cache.py:30",
                "cache",
                "threads=T0,T1 prev=WRITE@cache.py:12 curr=WRITE@cache.py:30",
            ),
            make_ev(6, "T0", EventKind::SyncAcquire, "lock", "Main.java:40", "L1", ""),
            make_ev(7, "T0", EventKind::SyncAcquire, "lock", "Main.java:41", "L2", ""),
            make_ev(8, "T0", EventKind::SyncRelease, "unlock", "Main.java:42", "L2", ""),
            make_ev(9, "T0", EventKind::SyncRelease, "unlock", "Main.java:43", "L1", ""),
            make_ev(10, "T1", EventKind::SyncAcquire, "lock", "Main.java:50", "L2", ""),
            make_ev(11, "T1", EventKind::SyncAcquire, "lock", "Main.java:51", "L1", ""),
            make_ev(12, "T0", EventKind::MemWrite, "write", "Main.java:60", "raw_var", ""),
            make_ev(13, "T1", EventKind::MemWrite, "write", "Main.java:70", "raw_var", ""),
            make_ev(
                14,
                "T1",
                EventKind::Step,
                "diag.lock_cycle",
                "lock.py:55",
                "A->B->A",
                "A->B(T0@lock.py:15); B->A(T1@lock.py:55)",
            ),
        ];

        let rec = dummy_parent_record("parent01", RunStatus::Pass, None);
        let cands = extract_candidates(&rec, &events);

        assert!(cands.iter().any(|c| c.kind == CandidateKind::DataRace && c.resource == "count"));
        assert!(cands.iter().any(|c| c.kind == CandidateKind::DataRace && c.resource == "cache"));
        assert!(cands.iter().any(|c| c.kind == CandidateKind::DataRace && c.resource == "raw_var"));
        assert!(cands.iter().any(|c| c.kind == CandidateKind::LockCycle && c.resource == "L1->L2->L1"));
        assert!(cands.iter().any(|c| c.kind == CandidateKind::LockCycle && c.resource == "A->B->A"));

        // Also check DeadlockInfo fallback when no diag.lock_cycle is present
        let dl_rec = dummy_parent_record(
            "dl01",
            RunStatus::Deadlock,
            Some(FailureInfo {
                kind: "deadlock".to_string(),
                message: "cycle".to_string(),
                step: Some(5),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: Some(DeadlockInfo {
                    cycle: vec![
                        DeadlockEdge {
                            thread: "T0".to_string(),
                            holds: vec!["M1".to_string()],
                            waits_for: "M2".to_string(),
                        },
                        DeadlockEdge {
                            thread: "T1".to_string(),
                            holds: vec!["M2".to_string()],
                            waits_for: "M1".to_string(),
                        },
                    ],
                }),
                divergence: None,
            }),
        );
        let dl_cands = extract_candidates(&dl_rec, &[]);
        assert_eq!(dl_cands.len(), 1);
        assert_eq!(dl_cands[0].kind, CandidateKind::LockCycle);
    }

    #[test]
    fn confirm_distinguishes_confirmed_vs_benign_race_and_lock_cycle() {
        /// Mock adapter:
        /// - Candidate 1 ("harmful", steps 2/3, fork_step=1): when forked with strategy "conflict",
        ///   reverses B before A and fails!
        /// - Candidate 2 ("benign", steps 4/5, fork_step=3): reverses B before A on "starve",
        ///   yet still passes!
        /// - Candidate 3 ("L1->L2->L1", steps 6/7, fork_step=5): deadlocks on "wakeup"!
        struct ConfirmMockAdapter;
        impl WorkerAdapter for ConfirmMockAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")
strategy=$(sed -n 's/.*"strategy": *"\([^"]*\)".*/\1/p' "$cfg")

if [ "$fork_step" = "1" ] && [ "$strategy" = "conflict" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"MEM_READ","op":"read","loc":"App.java:20","res":"harmful","detail":""}
{"step":3,"t":30,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:10","res":"harmful","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":3,"virtualTimeNs":30,"failure":{"kind":"assertion","message":"race broke invariant","step":3,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi

if [ "$fork_step" = "3" ] && [ "$strategy" = "starve" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:10","res":"harmful","detail":""}
{"step":3,"t":30,"tid":"T1","kind":"MEM_READ","op":"read","loc":"App.java:20","res":"harmful","detail":""}
{"step":4,"t":40,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"App.java:40","res":"benign","detail":""}
{"step":5,"t":50,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:30","res":"benign","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":5,"virtualTimeNs":50,"failure":null}
EOF
  exit 0
fi

if [ "$fork_step" = "5" ] && [ "$strategy" = "wakeup" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:10","res":"harmful","detail":""}
{"step":3,"t":30,"tid":"T1","kind":"MEM_READ","op":"read","loc":"App.java:20","res":"harmful","detail":""}
{"step":4,"t":40,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:30","res":"benign","detail":""}
{"step":5,"t":50,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"App.java:40","res":"benign","detail":""}
{"step":6,"t":60,"tid":"T1","kind":"SYNC_ACQUIRE","op":"lock","loc":"App.java:60","res":"L2","detail":""}
{"step":7,"t":70,"tid":"T0","kind":"SYNC_ACQUIRE","op":"lock","loc":"App.java:50","res":"L1","detail":""}
{"step":8,"t":80,"tid":"T0","kind":"DEADLOCK","op":"deadlock","loc":"App.java:51","res":"L2","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"deadlock","exitCode":1,"steps":8,"virtualTimeNs":80,"failure":{"kind":"deadlock","message":"AB-BA deadlock confirmed","step":8,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi

# Default: parent-like passing order
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:10","res":"harmful","detail":""}
{"step":3,"t":30,"tid":"T1","kind":"MEM_READ","op":"read","loc":"App.java:20","res":"harmful","detail":""}
{"step":4,"t":40,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:30","res":"benign","detail":""}
{"step":5,"t":50,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"App.java:40","res":"benign","detail":""}
{"step":6,"t":60,"tid":"T0","kind":"SYNC_ACQUIRE","op":"lock","loc":"App.java:50","res":"L1","detail":""}
{"step":7,"t":70,"tid":"T1","kind":"SYNC_ACQUIRE","op":"lock","loc":"App.java:60","res":"L2","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":70,"failure":null}
EOF
exit 0
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let (parent_id, parent_dir) = store.allocate_run_dir("parent01").unwrap();

        let parent_events = vec![
            make_ev(0, "T0", EventKind::RunStart, "start", "", "", ""),
            make_ev(1, "T0", EventKind::ThreadCreate, "spawn", "App.java:1", "T1", ""),
            make_ev(2, "T0", EventKind::MemWrite, "write", "App.java:10", "harmful", ""),
            make_ev(3, "T1", EventKind::MemRead, "read", "App.java:20", "harmful", ""),
            make_ev(4, "T0", EventKind::MemWrite, "write", "App.java:30", "benign", ""),
            make_ev(5, "T1", EventKind::MemWrite, "write", "App.java:40", "benign", ""),
            make_ev(6, "T0", EventKind::SyncAcquire, "lock", "App.java:50", "L1", ""),
            make_ev(7, "T1", EventKind::SyncAcquire, "lock", "App.java:60", "L2", ""),
            make_ev(
                8,
                "T1",
                EventKind::Step,
                "diag.data_race",
                "App.java:20",
                "harmful",
                "T1 READ@App.java:20 vs T0 WRITE@App.java:10",
            ),
            make_ev(
                9,
                "T1",
                EventKind::Step,
                "diag.data_race",
                "App.java:40",
                "benign",
                "T1 WRITE@App.java:40 vs T0 WRITE@App.java:30",
            ),
            make_ev(
                10,
                "T1",
                EventKind::Step,
                "diag.lock_cycle",
                "App.java:60",
                "L1->L2->L1",
                "edges=[T0@App.java:50(L1->L2), T1@App.java:60(L2->L1)]",
            ),
        ];
        fs::write(
            parent_dir.join("events.jsonl"),
            serialize_events(&parent_events).unwrap(),
        )
        .unwrap();
        let parent_rec = dummy_parent_record(&parent_id, RunStatus::Pass, None);
        store.write_run_record(&parent_dir, &parent_rec).unwrap();

        let report = execute_confirm(&store, &ConfirmMockAdapter, &parent_rec, &parent_dir, 4).unwrap();
        assert_eq!(report.total_candidates, 3);
        assert_eq!(report.confirmed_count, 2);
        assert_eq!(report.benign_count, 1);
        assert_eq!(report.failing_run_ids.len(), 2);

        let harmful = report
            .candidates
            .iter()
            .find(|c| c.candidate.resource == "harmful")
            .unwrap();
        assert_eq!(harmful.status, ConfirmStatus::Confirmed);
        assert!(harmful.observed_a_before_b);
        assert!(harmful.observed_b_before_a);
        assert!(harmful.failing_run_id.is_some());

        let benign = report
            .candidates
            .iter()
            .find(|c| c.candidate.resource == "benign")
            .unwrap();
        assert_eq!(benign.status, ConfirmStatus::Benign);
        assert!(benign.observed_a_before_b);
        assert!(benign.observed_b_before_a);
        assert!(benign.failing_run_id.is_none());

        let cycle = report
            .candidates
            .iter()
            .find(|c| c.candidate.kind == CandidateKind::LockCycle)
            .unwrap();
        assert_eq!(cycle.status, ConfirmStatus::Confirmed);
        assert!(cycle.failing_run_id.is_some());

        // Passing ephemeral forks were cleaned up; only parent + 2 failing runs remain.
        let listed = store.list_runs(None, None, 100).unwrap();
        assert_eq!(listed.len(), 3);
    }

    #[test]
    fn r08_execute_confirm_rejects_non_target_failures_and_unattributed_failures_as_inconclusive() {
        struct NonTargetForkAdapter {
            fork_mode: &'static str,
        }

        impl WorkerAdapter for NonTargetForkAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
strategy=$(sed -n 's/.*"strategy": *"\([^"]*\)".*/\1/p' "$cfg")
mode="{mode}"

write_ab_events() {{
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:1","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:10","res":"shared","detail":""}}
{{"step":3,"t":30,"tid":"T1","kind":"MEM_READ","op":"read","loc":"App.java:20","res":"shared","detail":""}}
EOF
}}

write_ba_events() {{
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:1","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T1","kind":"MEM_READ","op":"read","loc":"App.java:20","res":"shared","detail":""}}
{{"step":3,"t":30,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:10","res":"shared","detail":""}}
EOF
}}

if [ "$mode" = "same_order_fail" ]; then
  write_ab_events
  echo '{{"status":"fail","exitCode":1,"steps":3,"virtualTimeNs":30,"failure":{{"kind":"assertion","message":"failed in AB same as passing parent","step":3,"thread":"T1","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
  exit 1
elif [ "$mode" = "unobserved_order_fail" ]; then
  echo '{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}' > "$run_dir/events.jsonl"
  echo '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{{"kind":"assertion","message":"unrelated crash before race","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
  exit 1
elif [ "$strategy" != "conflict" ]; then
  write_ab_events
  echo '{{"status":"pass","exitCode":0,"steps":3,"virtualTimeNs":30,"failure":null}}' > "$run_dir/.worker_result.json"
  exit 0
fi

write_ba_events
case "$mode" in
  harness_error)
    echo '{{"status":"harness_error","exitCode":1,"steps":0,"virtualTimeNs":0,"failure":{{"kind":"agent","message":"agent died","step":0,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
    ;;
  divergence)
    echo '{{"status":"divergence","exitCode":1,"steps":2,"virtualTimeNs":20,"failure":{{"kind":"divergence","message":"schedule diverged","step":2,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
    ;;
  instrumentation_abort)
    echo '{{"status":"error","exitCode":1,"steps":2,"virtualTimeNs":20,"failure":{{"kind":"instrumentation_abort","message":"bci failure","step":2,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
    ;;
  step_budget_exhausted)
    echo '{{"status":"timeout","exitCode":1,"steps":200,"virtualTimeNs":2000,"failure":{{"kind":"step_budget_exhausted","message":"hit max-steps","step":200,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
    ;;
  target_not_reached)
    echo '{{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"targetReached":false,"failure":null}}' > "$run_dir/.worker_result.json"
    exit 0
    ;;
esac
"#,
                    mode = self.fork_mode
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        for mode in [
            "harness_error",
            "divergence",
            "instrumentation_abort",
            "step_budget_exhausted",
            "target_not_reached",
            "same_order_fail",
            "unobserved_order_fail",
        ] {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let (parent_id, parent_dir) = store.allocate_run_dir("parent_r08").unwrap();
            let parent_events = vec![
                make_ev(0, "T0", EventKind::RunStart, "start", "", "", ""),
                make_ev(1, "T0", EventKind::ThreadCreate, "spawn", "App.java:1", "T1", ""),
                make_ev(2, "T0", EventKind::MemWrite, "write", "App.java:10", "shared", ""),
                make_ev(3, "T1", EventKind::MemRead, "read", "App.java:20", "shared", ""),
                make_ev(
                    4,
                    "T1",
                    EventKind::Step,
                    "diag.data_race",
                    "App.java:20",
                    "shared",
                    "T1 READ@App.java:20 vs T0 WRITE@App.java:10",
                ),
            ];
            fs::write(
                parent_dir.join("events.jsonl"),
                serialize_events(&parent_events).unwrap(),
            )
            .unwrap();
            let parent_rec = dummy_parent_record(&parent_id, RunStatus::Pass, None);
            store.write_run_record(&parent_dir, &parent_rec).unwrap();

            let report = execute_confirm(
                &store,
                &NonTargetForkAdapter { fork_mode: mode },
                &parent_rec,
                &parent_dir,
                3,
            )
            .unwrap();
            assert_eq!(report.total_candidates, 1, "mode={mode}");
            assert_eq!(report.confirmed_count, 0, "mode={mode} must never confirm: {report:?}");
            assert_eq!(report.benign_count, 0, "mode={mode} must never be benign: {report:?}");
            assert_eq!(report.inconclusive_count, 1, "mode={mode}: {report:?}");
            assert_eq!(report.candidates[0].status, ConfirmStatus::Inconclusive, "mode={mode}");
            assert!(report.candidates[0].failing_run_id.is_none(), "mode={mode}");
            assert!(report.failing_run_ids.is_empty(), "mode={mode}");
            // Ephemeral failing/invalid runs must be cleaned up when not Confirmed.
            assert_eq!(store.list_runs(None, None, 100).unwrap().len(), 1, "mode={mode}");
        }
    }

    #[test]
    fn confirm_returns_inconclusive_when_reverse_order_never_exercised_and_forwards_policy() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Debug, PartialEq)]
        struct SeenReq {
            target_kind: String,
            preempt_on: String,
            port_isolation: bool,
            port_range_base: Option<u16>,
            port_range_size: Option<u16>,
            netns: bool,
        }

        struct SameOrderOnlyAdapter {
            seen: Arc<Mutex<Vec<SeenReq>>>,
        }
        impl WorkerAdapter for SameOrderOnlyAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.seen.lock().unwrap().push(SeenReq {
                    target_kind: req.target_kind.clone(),
                    preempt_on: req.preempt_on.clone(),
                    port_isolation: req.port_isolation,
                    port_range_base: req.port_range_base,
                    port_range_size: req.port_range_size,
                    netns: req.netns,
                });
                // Always writes A-before-B pass (never B-before-A!).
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<'EOF'
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:10","res":"shared","detail":""}
{"step":3,"t":30,"tid":"T1","kind":"MEM_READ","op":"read","loc":"App.java:20","res":"shared","detail":""}
EOF
echo '{"status":"pass","exitCode":0,"steps":3,"virtualTimeNs":30,"failure":null}' > "$run_dir/.worker_result.json"
exit 0
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let (parent_id, parent_dir) = store.allocate_run_dir("parent_ord").unwrap();
        let parent_events = vec![
            make_ev(0, "T0", EventKind::RunStart, "start", "", "", ""),
            make_ev(1, "T0", EventKind::ThreadCreate, "spawn", "App.java:1", "T1", ""),
            make_ev(2, "T0", EventKind::MemWrite, "write", "App.java:10", "shared", ""),
            make_ev(3, "T1", EventKind::MemRead, "read", "App.java:20", "shared", ""),
            make_ev(
                4,
                "T1",
                EventKind::Step,
                "diag.data_race",
                "App.java:20",
                "shared",
                "T1 READ@App.java:20 vs T0 WRITE@App.java:10",
            ),
        ];
        fs::write(
            parent_dir.join("events.jsonl"),
            serialize_events(&parent_events).unwrap(),
        )
        .unwrap();

        let mut parent_rec = dummy_parent_record(&parent_id, RunStatus::Pass, None);
        parent_rec.set_target_kind(Some("junit".to_string()));
        parent_rec.set_preempt_on(Some("shared-op".to_string()));
        parent_rec.command = vec![
            "unshare".to_string(),
            "-rn".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            "exec \"$@\"".to_string(),
            "_".to_string(),
            "/usr/bin/java".to_string(),
        ];
        store.write_run_record(&parent_dir, &parent_rec).unwrap();

        let wc = serde_json::json!({
            "runId": parent_id,
            "runDir": parent_dir.to_string_lossy(),
            "mode": "run",
            "strategy": "pct",
            "seed": 0,
            "depth": 3,
            "maxSteps": 200,
            "timeoutVirtualNs": 1000000000u64,
            "forkFromStep": null,
            "parentSchedulePath": null,
            "parentEventsPath": null,
            "target": "AppTest#testRace",
            "targetKind": "junit",
            "preemptOn": "shared-op",
            "debug": false,
            "unmanagedBlockMs": 2000,
            "portIsolation": true,
            "portRangeStart": 22000,
            "portRangeEnd": 22031
        });
        fs::write(
            parent_dir.join(".worker_config.json"),
            serde_json::to_string_pretty(&wc).unwrap(),
        )
        .unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let policy = RecordedLaunchPolicy {
            netns: false, // Test build_command without requiring Linux unshare binary at runtime.
            ..load_recorded_launch_policy(&parent_rec, Some(&parent_dir))
        };
        assert_eq!(policy.target_kind.as_deref(), Some("junit"));
        assert_eq!(policy.preempt_on.as_deref(), Some("shared-op"));
        assert!(policy.port_isolation);
        assert_eq!(policy.port_range_base, Some(22000));
        assert_eq!(policy.port_range_size, Some(32));

        let report = execute_confirm_with_policy(
            &store,
            &SameOrderOnlyAdapter {
                seen: Arc::clone(&seen),
            },
            &parent_rec,
            &parent_dir,
            2,
            Some(policy),
        )
        .unwrap();

        // Only A-before-B ever passed; B-before-A was never observed -> must NOT be Benign!
        assert_eq!(report.benign_count, 0);
        assert_eq!(report.inconclusive_count, 1);
        assert_eq!(report.candidates[0].status, ConfirmStatus::Inconclusive);
        assert_eq!(
            report.candidates[0].failure_kind.as_deref(),
            Some("ordering_not_exercised")
        );

        let recorded_reqs = seen.lock().unwrap();
        assert!(!recorded_reqs.is_empty());
        for r in recorded_reqs.iter() {
            assert_eq!(r.target_kind, "junit");
            assert_eq!(r.preempt_on, "shared-op");
            assert!(r.port_isolation);
            assert_eq!(r.port_range_base, Some(22000));
            assert_eq!(r.port_range_size, Some(32));
        }

        // Direct build_fork_request with netns=true policy forwards netns & no_warm_pool as well.
        let raw_policy = load_recorded_launch_policy(&parent_rec, Some(&parent_dir));
        assert!(raw_policy.netns);
        let fork_req = build_fork_request(
            &parent_rec,
            &parent_dir,
            1,
            StrategyKind::Conflict,
            42,
            Vec::new(),
            &raw_policy,
        );
        assert!(fork_req.netns);
        assert!(fork_req.no_warm_pool);
        assert_eq!(fork_req.target_kind, "junit");
        assert_eq!(fork_req.preempt_on, "shared-op");
        assert!(fork_req.port_isolation);
        assert_eq!(fork_req.port_range_base, Some(22000));
        assert_eq!(fork_req.port_range_size, Some(32));
    }

    #[test]
    fn confirm_endpoint_matching_requires_exact_resource_op_and_normalized_lock_set() {
        let race_cand = CandidatePair {
            id: "data_race:shared:T0@App.java:10|T1@App.java:20".to_string(),
            kind: CandidateKind::DataRace,
            resource: "shared".to_string(),
            tid_a: "T0".to_string(),
            op_a: "WRITE".to_string(),
            loc_a: "App.java:10".to_string(),
            step_a: 2,
            tid_b: "T1".to_string(),
            op_b: "READ".to_string(),
            loc_b: "App.java:20".to_string(),
            step_b: 3,
        };

        // Non-memory event at exact (tid, loc) must NOT match.
        let non_mem = vec![
            make_ev(1, "T0", EventKind::Step, "step", "App.java:10", "shared", ""),
            make_ev(2, "T1", EventKind::MemRead, "read", "App.java:20", "shared", ""),
        ];
        assert!(observed_order(&non_mem, &race_cand).is_none());

        // Different resource at exact (tid, loc) must NOT match.
        let wrong_res = vec![
            make_ev(1, "T0", EventKind::MemWrite, "write", "App.java:10", "other", ""),
            make_ev(2, "T1", EventKind::MemRead, "read", "App.java:20", "shared", ""),
        ];
        assert!(observed_order(&wrong_res, &race_cand).is_none());

        // Incompatible memory operation (read vs expected WRITE) must NOT match.
        let wrong_op = vec![
            make_ev(1, "T0", EventKind::MemRead, "read", "App.java:10", "shared", ""),
            make_ev(2, "T1", EventKind::MemRead, "read", "App.java:20", "shared", ""),
        ];
        assert!(observed_order(&wrong_op, &race_cand).is_none());

        // Exact matching (tid, res, loc, op) observes order cleanly.
        let matched_race = vec![
            make_ev(1, "T1", EventKind::MemRead, "read", "App.java:20", "shared", ""),
            make_ev(2, "T0", EventKind::MemWrite, "write", "App.java:10", "shared", ""),
        ];
        assert!(observed_order(&matched_race, &race_cand).is_some());

        // Lock cycle matching rejects substring / empty / partial lock sets and accepts
        // normalized exact lock-set matches regardless of cycle rotation.
        let lock_cand = CandidatePair {
            id: "lock_cycle:L1->L2->L1:T0@App.java:50|T1@App.java:60".to_string(),
            kind: CandidateKind::LockCycle,
            resource: "L1->L2->L1".to_string(),
            tid_a: "T0".to_string(),
            op_a: "L1->L2".to_string(),
            loc_a: "App.java:50".to_string(),
            step_a: 6,
            tid_b: "T1".to_string(),
            op_b: "L2->L1".to_string(),
            loc_b: "App.java:60".to_string(),
            step_b: 7,
        };

        let substr_or_empty = vec![
            make_ev(1, "T0", EventKind::SyncAcquire, "lock", "", "L", ""),
            make_ev(2, "T1", EventKind::SyncAcquire, "lock", "", "", ""),
        ];
        assert!(observed_order(&substr_or_empty, &lock_cand).is_none());

        let partial_only_l1 = vec![
            make_ev(1, "T0", EventKind::SyncAcquire, "lock", "App.java:50", "L1", ""),
            make_ev(2, "T1", EventKind::SyncAcquire, "lock", "App.java:60", "L1", ""),
        ];
        assert!(observed_order(&partial_only_l1, &lock_cand).is_none());

        let mismatched_cycle = vec![
            make_ev(1, "T0", EventKind::SyncAcquire, "lock", "App.java:50", "L1->L3->L1", ""),
            make_ev(2, "T1", EventKind::SyncAcquire, "lock", "App.java:60", "L2", ""),
        ];
        assert!(observed_order(&mismatched_cycle, &lock_cand).is_none());

        let rotated_cycle = vec![
            make_ev(1, "T1", EventKind::SyncAcquire, "lock", "App.java:60", "L2<->L1", ""),
            make_ev(2, "T0", EventKind::SyncAcquire, "lock", "App.java:50", "L1<->L2", ""),
        ];
        assert!(observed_order(&rotated_cycle, &lock_cand).is_some());
    }

    #[test]
    fn confirm_requires_consistent_opposing_evidence_when_ba_both_passes_and_fails() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Scenario 1: AB passes, BA passes FIRST then BA fails (even on attempt 1 of BA or after
        // parent passed BA) -> must NEVER return Confirmed!
        struct MixedBaAdapter {
            calls: AtomicUsize,
            ba_pass_before_fail: bool,
        }
        impl WorkerAdapter for MixedBaAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let idx = self.calls.fetch_add(1, Ordering::SeqCst);
                let ev_and_res = if idx == 0 {
                    // Attempt 0: AB passes
                    r#"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$1/events.jsonl"
echo '{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:1","res":"T1","detail":""}' >> "$1/events.jsonl"
echo '{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:10","res":"shared","detail":""}' >> "$1/events.jsonl"
echo '{"step":3,"t":30,"tid":"T1","kind":"MEM_READ","op":"read","loc":"App.java:20","res":"shared","detail":""}' >> "$1/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":3,"virtualTimeNs":30,"failure":null}' > "$1/.worker_result.json"
exit 0
"#
                } else if (self.ba_pass_before_fail && idx == 1) || (!self.ba_pass_before_fail && idx >= 2) {
                    // BA passes
                    r#"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$1/events.jsonl"
echo '{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:1","res":"T1","detail":""}' >> "$1/events.jsonl"
echo '{"step":2,"t":20,"tid":"T1","kind":"MEM_READ","op":"read","loc":"App.java:20","res":"shared","detail":""}' >> "$1/events.jsonl"
echo '{"step":3,"t":30,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:10","res":"shared","detail":""}' >> "$1/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":3,"virtualTimeNs":30,"failure":null}' > "$1/.worker_result.json"
exit 0
"#
                } else {
                    // BA fails
                    r#"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$1/events.jsonl"
echo '{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:1","res":"T1","detail":""}' >> "$1/events.jsonl"
echo '{"step":2,"t":20,"tid":"T1","kind":"MEM_READ","op":"read","loc":"App.java:20","res":"shared","detail":""}' >> "$1/events.jsonl"
echo '{"step":3,"t":30,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:10","res":"shared","detail":""}' >> "$1/events.jsonl"
echo '{"status":"fail","exitCode":1,"steps":3,"virtualTimeNs":30,"failure":{"kind":"assertion","message":"intermittent BA failure","step":3,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$1/.worker_result.json"
exit 1
"#
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        ev_and_res.to_string(),
                        "sh".to_string(),
                        run_dir.display().to_string(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        // Case A: parent observed AB passing; forks see AB pass, BA pass, BA fail -> Inconclusive!
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let (parent_id, parent_dir) = store.allocate_run_dir("parent_mixed").unwrap();
        let parent_events = vec![
            make_ev(0, "T0", EventKind::RunStart, "start", "", "", ""),
            make_ev(1, "T0", EventKind::ThreadCreate, "spawn", "App.java:1", "T1", ""),
            make_ev(2, "T0", EventKind::MemWrite, "write", "App.java:10", "shared", ""),
            make_ev(3, "T1", EventKind::MemRead, "read", "App.java:20", "shared", ""),
            make_ev(
                4,
                "T1",
                EventKind::Step,
                "diag.data_race",
                "App.java:20",
                "shared",
                "T1 READ@App.java:20 vs T0 WRITE@App.java:10",
            ),
        ];
        fs::write(
            parent_dir.join("events.jsonl"),
            serialize_events(&parent_events).unwrap(),
        )
        .unwrap();
        let parent_rec = dummy_parent_record(&parent_id, RunStatus::Pass, None);
        store.write_run_record(&parent_dir, &parent_rec).unwrap();

        let report = execute_confirm(
            &store,
            &MixedBaAdapter {
                calls: AtomicUsize::new(0),
                ba_pass_before_fail: true,
            },
            &parent_rec,
            &parent_dir,
            2,
        )
        .unwrap();
        assert_eq!(report.confirmed_count, 0, "{report:?}");
        assert_eq!(report.benign_count, 0, "{report:?}");
        assert_eq!(report.inconclusive_count, 1, "{report:?}");
        assert_eq!(report.candidates[0].status, ConfirmStatus::Inconclusive);
        assert!(report.failing_run_ids.is_empty());

        // Case B: parent itself passed under B-before-A (`passed_b_before_a = true`), then forks
        // see AB pass and BA fail -> BA both passed and failed, must return Inconclusive!
        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().join("runs2"));
        let (p2_id, p2_dir) = store2.allocate_run_dir("parent_ba_pass").unwrap();
        let p2_events = vec![
            make_ev(0, "T0", EventKind::RunStart, "start", "", "", ""),
            make_ev(1, "T0", EventKind::ThreadCreate, "spawn", "App.java:1", "T1", ""),
            make_ev(2, "T1", EventKind::MemRead, "read", "App.java:20", "shared", ""),
            make_ev(3, "T0", EventKind::MemWrite, "write", "App.java:10", "shared", ""),
            make_ev(
                4,
                "T1",
                EventKind::Step,
                "diag.data_race",
                "App.java:20",
                "shared",
                "T1 READ@App.java:20 vs T0 WRITE@App.java:10",
            ),
        ];
        fs::write(
            p2_dir.join("events.jsonl"),
            serialize_events(&p2_events).unwrap(),
        )
        .unwrap();
        let p2_rec = dummy_parent_record(&p2_id, RunStatus::Pass, None);
        store2.write_run_record(&p2_dir, &p2_rec).unwrap();

        let report2 = execute_confirm(
            &store2,
            &MixedBaAdapter {
                calls: AtomicUsize::new(0),
                ba_pass_before_fail: false,
            },
            &p2_rec,
            &p2_dir,
            2,
        )
        .unwrap();
        assert_eq!(report2.confirmed_count, 0, "{report2:?}");
        assert_eq!(report2.inconclusive_count, 1, "{report2:?}");
        assert_eq!(report2.candidates[0].status, ConfirmStatus::Inconclusive);
        assert!(report2.failing_run_ids.is_empty());
    }
}
