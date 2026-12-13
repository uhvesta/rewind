//! Predictive concurrency analyses and partial-order-aware scheduling for Rewind traces.
//!
//! Implements four complementary algorithms over [`CanonicalEvent`] traces:
//! 1. **SyncP (POPL '21)** — Sync-Preserving predictive race detection with sound,
//!    zero-false-positive reordering witnesses.
//! 2. **OSR (ICSE '24)** — Single-pass $O(|E|)$ ownership-state-machine race detector.
//! 3. **AeroDrome (PLDI '20)** — Linear-time single-trace atomicity violation detector
//!    for single-variable triples and multi-variable conflict cycles.
//! 4. **POS** — Deterministic seeded Partial-Order Sampling priority assigner.

use crate::prng::SplitMix64;
use crate::schema::{CanonicalEvent, EventKind};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};

/// PRNG salt for POS priority assignment (`"REWINDPO"`).
const POS_SALT: u64 = 0x5245_5749_4E44_504F;

// ============================================================================
// Shared Synchronization Classification Helpers
// ============================================================================

/// Returns `true` if `op` contains `token` as an ASCII alphanumeric/underscore word.
fn op_has_token(op_lower: &str, token: &str) -> bool {
    op_lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|part| part == token)
}

/// Returns `true` if `res` names a one-shot handoff primitive (latch/future/event/queue/join).
fn is_one_shot_handoff_res(res: &str) -> bool {
    let r = res.to_ascii_lowercase();
    r.contains("latch")
        || r.contains("future")
        || r.contains("event")
        || r.contains("queue")
        || r.starts_with("join:")
}

/// Returns `true` if `op` looks like a FIFO queue/channel operation.
fn is_queue_op(op_lower: &str, res: &str) -> bool {
    op_lower.contains("queue")
        || res.to_ascii_lowercase().contains("queue")
        || op_has_token(op_lower, "put")
        || op_has_token(op_lower, "offer")
        || op_has_token(op_lower, "enqueue")
        || op_has_token(op_lower, "send")
        || op_has_token(op_lower, "take")
        || op_has_token(op_lower, "poll")
        || op_has_token(op_lower, "dequeue")
        || op_has_token(op_lower, "recv")
}

/// Returns `true` if `ev` represents a one-shot release/handoff (latch countdown,
/// future completion, event set, or queue send/put).
fn is_one_shot_release_op(ev: &CanonicalEvent) -> bool {
    if !matches!(ev.kind, EventKind::SyncRelease | EventKind::Step) {
        return false;
    }
    let op = ev.op.to_ascii_lowercase();
    if op.contains("countdown")
        || op.contains("count_down")
        || op_has_token(&op, "complete")
        || op.contains("event.set")
        || op.contains("queue.put")
        || op.contains("queue.offer")
        || op.contains("queue.enqueue")
        || op.contains("queue.send")
        || op_has_token(&op, "put")
        || op_has_token(&op, "offer")
        || op_has_token(&op, "enqueue")
        || op_has_token(&op, "send")
    {
        return true;
    }
    ev.kind == EventKind::SyncRelease
        && is_one_shot_handoff_res(&ev.res)
        && (op_has_token(&op, "set") || op.is_empty())
}

/// Returns `true` if `ev` represents a one-shot acquire/await (latch await,
/// future get/join, event wait, or queue take/poll/recv).
fn is_one_shot_acquire_op(ev: &CanonicalEvent) -> bool {
    if !matches!(ev.kind, EventKind::SyncAcquire | EventKind::Step) {
        return false;
    }
    let op = ev.op.to_ascii_lowercase();
    if op_has_token(&op, "await")
        || op_has_token(&op, "wait")
        || op_has_token(&op, "get")
        || op_has_token(&op, "join")
        || op.contains("queue.take")
        || op.contains("queue.poll")
        || op.contains("queue.dequeue")
        || op.contains("queue.recv")
        || op_has_token(&op, "take")
        || op_has_token(&op, "poll")
        || op_has_token(&op, "dequeue")
        || op_has_token(&op, "recv")
    {
        return true;
    }
    ev.kind == EventKind::SyncAcquire && is_one_shot_handoff_res(&ev.res)
}

/// If `ev` is a thread-join operation targeting a known child thread, returns that child `tid`.
fn extract_join_child<'a>(
    ev: &'a CanonicalEvent,
    known_tids: &HashSet<&str>,
) -> Option<&'a str> {
    if !matches!(
        ev.kind,
        EventKind::SyncAcquire | EventKind::Step | EventKind::SyncTry
    ) {
        return None;
    }
    if !ev.op.to_ascii_lowercase().contains("join") {
        return None;
    }
    let candidate = ev.res.strip_prefix("join:").unwrap_or(ev.res.as_str());
    if !candidate.is_empty() && known_tids.contains(candidate) {
        Some(candidate)
    } else {
        None
    }
}

/// Returns `true` if `ev` acquires a reentrant/mutex lock (excluding one-shot handoffs and joins).
fn is_mutex_acquire(ev: &CanonicalEvent, known_tids: &HashSet<&str>) -> bool {
    ev.kind == EventKind::SyncAcquire
        && !ev.res.is_empty()
        && !is_one_shot_acquire_op(ev)
        && extract_join_child(ev, known_tids).is_none()
}

/// Returns `true` if `ev` releases a reentrant/mutex lock (excluding one-shot handoffs).
fn is_mutex_release(ev: &CanonicalEvent) -> bool {
    ev.kind == EventKind::SyncRelease && !ev.res.is_empty() && !is_one_shot_release_op(ev)
}

// ============================================================================
// 1. SyncP (POPL '21) — Sync-Preserving Predictive Race Detector
// ============================================================================

/// Classification of a predicted data race.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RaceKind {
    /// Both conflicting accesses are memory writes.
    WriteWrite,
    /// First access in the recorded trace is a read, second is a write.
    ReadWrite,
    /// First access in the recorded trace is a write, second is a read.
    WriteRead,
}

/// Sound reordering witness prefix demonstrating how to schedule a predicted race.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RaceWitnessPrefix {
    /// Step at which the witness diverges from the original trace schedule.
    pub fork_step: u64,
    /// Thread that must be scheduled at `fork_step` to reach the race.
    pub forced_tid: String,
    /// Indices into the original `&[CanonicalEvent]` forming the valid prefix before `(i, j)`.
    pub witness_event_indices: Vec<usize>,
    /// Thread IDs corresponding to `witness_event_indices`.
    pub witness_schedule_tids: Vec<String>,
}

/// A predictive data race discovered by SyncP.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPRace {
    /// Shared memory resource / variable name.
    pub res: String,
    /// Conflicting access kind (`write_write`, `read_write`, or `write_read`).
    pub kind: RaceKind,
    /// Index of the earlier event in the recorded trace.
    pub first_index: usize,
    /// Index of the later event in the recorded trace.
    pub second_index: usize,
    /// Step number of `first_index`.
    pub first_step: u64,
    /// Step number of `second_index`.
    pub second_step: u64,
    /// Thread ID of `first_index`.
    pub first_tid: String,
    /// Thread ID of `second_index`.
    pub second_tid: String,
    /// Source location of `first_index`.
    pub first_loc: String,
    /// Source location of `second_index`.
    pub second_loc: String,
    /// True if standard Happens-Before ordered `first_index < second_index` via an unrelated lock.
    pub hidden_from_hb: bool,
    /// Sound witness prefix reaching a state where both racing accesses are concurrently enabled.
    pub witness: RaceWitnessPrefix,
}

/// Summary report returned by [`detect_syncp_races`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPReport {
    /// Sound predictive races detected (sorted by `(first_index, second_index)`).
    pub races: Vec<SyncPRace>,
    /// Total distinct conflicting cross-thread access pairs examined.
    pub pairs_checked: usize,
    /// Pairs pruned immediately due to sharing a held mutex lock.
    pub pairs_pruned_common_lock: usize,
    /// Pairs pruned as causally/sync-preservingly ordered (no feasible witness).
    pub pairs_pruned_causal: usize,
}

#[derive(Clone, Debug)]
struct CriticalSection {
    acq_idx: usize,
    rel_idx: Option<usize>,
}

struct SyncPTraceData<'a> {
    events: &'a [CanonicalEvent],
    num_threads: usize,
    tid_idx: Vec<usize>,
    thread_events_vec: Vec<Vec<usize>>,
    po_pos: Vec<usize>,
    po_prev: Vec<Option<usize>>,
    critical_sections: Vec<CriticalSection>,
    locks_cs: BTreeMap<String, Vec<usize>>,
    held_locks: Vec<BTreeSet<String>>,
    held_cs_at: Vec<BTreeMap<String, usize>>,
    causal_preds: Vec<Vec<usize>>,
    rf_pred: Vec<Option<usize>>,
    event_vc: Vec<Vec<u64>>,
    var_accesses: BTreeMap<String, Vec<usize>>,
    var_writes: BTreeMap<String, Vec<usize>>,
    var_reads: BTreeMap<String, Vec<usize>>,
}

fn preprocess_syncp_trace(events: &[CanonicalEvent]) -> SyncPTraceData<'_> {
    let n = events.len();
    let mut tid_map: BTreeMap<String, usize> = BTreeMap::new();
    let mut known_tids: HashSet<&str> = HashSet::new();

    for ev in events {
        known_tids.insert(ev.tid.as_str());
        if ev.kind == EventKind::ThreadCreate && !ev.res.is_empty() {
            known_tids.insert(ev.res.as_str());
        }
    }

    let mut register_tid = |tid: &str| -> usize {
        if let Some(&id) = tid_map.get(tid) {
            id
        } else {
            let id = tid_map.len();
            tid_map.insert(tid.to_string(), id);
            id
        }
    };

    let mut tid_idx = Vec::with_capacity(n);
    for ev in events {
        tid_idx.push(register_tid(&ev.tid));
        if ev.kind == EventKind::ThreadCreate && !ev.res.is_empty() {
            register_tid(&ev.res);
        }
    }
    let num_threads = tid_map.len();

    let mut thread_events_vec: Vec<Vec<usize>> = vec![Vec::new(); num_threads];
    let mut po_pos = vec![0usize; n];
    let mut po_prev = vec![None; n];

    for (idx, &t) in tid_idx.iter().enumerate() {
        let pos = thread_events_vec[t].len();
        po_pos[idx] = pos;
        po_prev[idx] = thread_events_vec[t].last().copied();
        thread_events_vec[t].push(idx);
    }

    // Build causal handoff edges
    let mut causal_preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut thread_end_idx: HashMap<&str, usize> = HashMap::new();
    let mut one_shot_releases: HashMap<String, Vec<usize>> = HashMap::new();
    let mut queue_releases: HashMap<String, VecDeque<usize>> = HashMap::new();

    for (idx, ev) in events.iter().enumerate() {
        match ev.kind {
            EventKind::ThreadCreate if !ev.res.is_empty() => {
                if let Some(&child_t) = tid_map.get(ev.res.as_str()) {
                    let target = thread_events_vec[child_t]
                        .iter()
                        .copied()
                        .find(|&e| events[e].kind == EventKind::ThreadStart)
                        .or_else(|| thread_events_vec[child_t].first().copied());
                    if let Some(target_idx) = target {
                        if target_idx > idx {
                            causal_preds[target_idx].push(idx);
                        }
                    }
                }
            }
            EventKind::ThreadEnd => {
                thread_end_idx.insert(ev.tid.as_str(), idx);
            }
            _ => {}
        }

        if let Some(child_tid) = extract_join_child(ev, &known_tids) {
            if let Some(&end_idx) = thread_end_idx.get(child_tid) {
                if end_idx < idx {
                    causal_preds[idx].push(end_idx);
                }
            }
        }

        if is_one_shot_release_op(ev) && !ev.res.is_empty() {
            let op_lower = ev.op.to_ascii_lowercase();
            if is_queue_op(&op_lower, &ev.res) {
                queue_releases.entry(ev.res.clone()).or_default().push_back(idx);
            } else {
                one_shot_releases.entry(ev.res.clone()).or_default().push(idx);
            }
        } else if is_one_shot_acquire_op(ev) && !ev.res.is_empty() {
            let op_lower = ev.op.to_ascii_lowercase();
            if is_queue_op(&op_lower, &ev.res) {
                if let Some(q) = queue_releases.get_mut(&ev.res) {
                    if let Some(&front) = q.front() {
                        if front < idx {
                            q.pop_front();
                            if events[front].tid != ev.tid {
                                causal_preds[idx].push(front);
                            }
                        }
                    }
                }
            } else if let Some(rels) = one_shot_releases.get(&ev.res) {
                for &rel_idx in rels {
                    if rel_idx < idx && events[rel_idx].tid != ev.tid {
                        causal_preds[idx].push(rel_idx);
                    }
                }
            }
        }
    }

    // Track mutex critical sections and held lock sets
    let mut critical_sections: Vec<CriticalSection> = Vec::new();
    let mut locks_cs: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut held_locks: Vec<BTreeSet<String>> = vec![BTreeSet::new(); n];
    let mut held_cs_at: Vec<BTreeMap<String, usize>> = vec![BTreeMap::new(); n];
    let mut lock_depth: HashMap<(usize, String), usize> = HashMap::new();
    let mut active_cs: HashMap<(usize, String), usize> = HashMap::new();
    let mut cur_held_locks: Vec<BTreeSet<String>> = vec![BTreeSet::new(); num_threads];
    let mut cur_held_cs: Vec<BTreeMap<String, usize>> = vec![BTreeMap::new(); num_threads];

    // Standard Happens-Before vector clocks + read-from + variable access maps
    let mut cur_vc: Vec<Vec<u64>> = vec![vec![0u64; num_threads]; num_threads];
    let mut event_vc: Vec<Vec<u64>> = Vec::with_capacity(n);
    let mut last_lock_rel: HashMap<String, usize> = HashMap::new();

    let mut last_write: HashMap<String, usize> = HashMap::new();
    let mut rf_pred: Vec<Option<usize>> = vec![None; n];
    let mut var_accesses: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut var_writes: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut var_reads: BTreeMap<String, Vec<usize>> = BTreeMap::new();

    for (idx, ev) in events.iter().enumerate() {
        let t = tid_idx[idx];

        // 1. Mutex critical sections
        if is_mutex_acquire(ev, &known_tids) {
            let key = (t, ev.res.clone());
            let depth = lock_depth.entry(key.clone()).or_insert(0);
            if *depth == 0 {
                let cs_id = critical_sections.len();
                critical_sections.push(CriticalSection {
                    acq_idx: idx,
                    rel_idx: None,
                });
                locks_cs.entry(ev.res.clone()).or_default().push(cs_id);
                active_cs.insert(key, cs_id);
                cur_held_locks[t].insert(ev.res.clone());
                cur_held_cs[t].insert(ev.res.clone(), cs_id);
            }
            *depth += 1;
            held_locks[idx] = cur_held_locks[t].clone();
            held_cs_at[idx] = cur_held_cs[t].clone();
        } else if is_mutex_release(ev) {
            held_locks[idx] = cur_held_locks[t].clone();
            held_cs_at[idx] = cur_held_cs[t].clone();
            let key = (t, ev.res.clone());
            if let Some(depth) = lock_depth.get_mut(&key) {
                if *depth > 0 {
                    *depth -= 1;
                    if *depth == 0 {
                        if let Some(cs_id) = active_cs.remove(&key) {
                            critical_sections[cs_id].rel_idx = Some(idx);
                        }
                        cur_held_locks[t].remove(&ev.res);
                        cur_held_cs[t].remove(&ev.res);
                    }
                }
            }
        } else {
            held_locks[idx] = cur_held_locks[t].clone();
            held_cs_at[idx] = cur_held_cs[t].clone();
        }

        // 2. Standard HB vector clock
        for &p_idx in &causal_preds[idx] {
            if p_idx >= idx {
                continue;
            }
            for k in 0..num_threads {
                if event_vc[p_idx][k] > cur_vc[t][k] {
                    cur_vc[t][k] = event_vc[p_idx][k];
                }
            }
        }
        if is_mutex_acquire(ev, &known_tids) {
            if let Some(&rel_idx) = last_lock_rel.get(&ev.res) {
                for k in 0..num_threads {
                    if event_vc[rel_idx][k] > cur_vc[t][k] {
                        cur_vc[t][k] = event_vc[rel_idx][k];
                    }
                }
            }
        }
        cur_vc[t][t] += 1;
        event_vc.push(cur_vc[t].clone());
        if is_mutex_release(ev) && !cur_held_locks[t].contains(&ev.res) {
            last_lock_rel.insert(ev.res.clone(), idx);
        }

        // 3. Read-from and variable access tracking
        if !ev.res.is_empty() {
            match ev.kind {
                EventKind::MemWrite => {
                    last_write.insert(ev.res.clone(), idx);
                    var_accesses.entry(ev.res.clone()).or_default().push(idx);
                    var_writes.entry(ev.res.clone()).or_default().push(idx);
                }
                EventKind::MemRead => {
                    rf_pred[idx] = last_write.get(&ev.res).copied();
                    var_accesses.entry(ev.res.clone()).or_default().push(idx);
                    var_reads.entry(ev.res.clone()).or_default().push(idx);
                }
                _ => {}
            }
        }
    }

    SyncPTraceData {
        events,
        num_threads,
        tid_idx,
        thread_events_vec,
        po_pos,
        po_prev,
        critical_sections,
        locks_cs,
        held_locks,
        held_cs_at,
        causal_preds,
        rf_pred,
        event_vc,
        var_accesses,
        var_writes,
        var_reads,
    }
}

#[inline]
fn in_ideal(data: &SyncPTraceData<'_>, idx: usize, frontier: &[Option<usize>]) -> bool {
    let t = data.tid_idx[idx];
    let pos = data.po_pos[idx];
    matches!(frontier[t], Some(max_pos) if pos <= max_pos)
}

#[inline]
fn add_to_ideal(data: &SyncPTraceData<'_>, idx: usize, frontier: &mut [Option<usize>]) -> bool {
    let t = data.tid_idx[idx];
    let pos = data.po_pos[idx];
    match frontier[t] {
        Some(cur) if cur >= pos => false,
        _ => {
            frontier[t] = Some(pos);
            true
        }
    }
}

fn build_syncp_witness(data: &SyncPTraceData<'_>, i: usize, j: usize) -> Option<RaceWitnessPrefix> {
    let mut frontier: Vec<Option<usize>> = vec![None; data.num_threads];
    if let Some(pi) = data.po_prev[i] {
        add_to_ideal(data, pi, &mut frontier);
    }
    if let Some(pj) = data.po_prev[j] {
        add_to_ideal(data, pj, &mut frontier);
    }

    if in_ideal(data, i, &frontier) || in_ideal(data, j, &frontier) {
        return None;
    }

    // Fixed-point Sync-Preserving Ideal Closure
    loop {
        let mut changed = false;

        // (a) Causal & Fork-Join closure and (b) Read-From closure
        let snapshot = frontier.clone();
        for (t, max_pos_opt) in snapshot.into_iter().enumerate() {
            let Some(max_pos) = max_pos_opt else {
                continue;
            };
            for &e_idx in &data.thread_events_vec[t][..=max_pos] {
                for &p_idx in &data.causal_preds[e_idx] {
                    if add_to_ideal(data, p_idx, &mut frontier) {
                        changed = true;
                    }
                }
                if let Some(w_idx) = data.rf_pred[e_idx] {
                    if add_to_ideal(data, w_idx, &mut frontier) {
                        changed = true;
                    }
                }
            }
        }

        if in_ideal(data, i, &frontier) || in_ideal(data, j, &frontier) {
            return None;
        }

        // (c) Sync-Preserving Lock closure (POPL '21)
        for (lock, cs_ids) in &data.locks_cs {
            let held_i = data.held_cs_at[i].get(lock).copied();
            let held_j = data.held_cs_at[j].get(lock).copied();
            let mut prev_cs_in_i: Option<usize> = None;

            for &cs_id in cs_ids {
                let cs = &data.critical_sections[cs_id];
                if !in_ideal(data, cs.acq_idx, &frontier) {
                    continue;
                }
                if let Some(prev_id) = prev_cs_in_i {
                    let rel_idx = data.critical_sections[prev_id].rel_idx?;
                    if add_to_ideal(data, rel_idx, &mut frontier) {
                        changed = true;
                    }
                }
                if held_i.is_some_and(|h| h != cs_id) || held_j.is_some_and(|h| h != cs_id) {
                    let rel_idx = cs.rel_idx?;
                    if add_to_ideal(data, rel_idx, &mut frontier) {
                        changed = true;
                    }
                }
                prev_cs_in_i = Some(cs_id);
            }
        }

        if in_ideal(data, i, &frontier) || in_ideal(data, j, &frontier) {
            return None;
        }

        if !changed {
            break;
        }
    }

    // Collect nodes in ideal I, sorted by original trace index
    let mut ideal_nodes: Vec<usize> = Vec::new();
    for (t, max_pos_opt) in frontier.iter().enumerate() {
        if let Some(max_pos) = *max_pos_opt {
            ideal_nodes.extend_from_slice(&data.thread_events_vec[t][..=max_pos]);
        }
    }
    ideal_nodes.sort_unstable();

    let m = ideal_nodes.len();
    let mut local_of: HashMap<usize, usize> = HashMap::with_capacity(m);
    for (local, &orig) in ideal_nodes.iter().enumerate() {
        local_of.insert(orig, local);
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); m];
    let mut indegree: Vec<usize> = vec![0; m];
    let mut add_edge = |u_orig: usize, v_orig: usize| {
        if u_orig == v_orig {
            return;
        }
        if let (Some(&u), Some(&v)) = (local_of.get(&u_orig), local_of.get(&v_orig)) {
            adj[u].push(v);
            indegree[v] += 1;
        }
    };

    // 1. PO edges
    for (t, max_pos_opt) in frontier.iter().enumerate() {
        if let Some(max_pos) = *max_pos_opt {
            for pos in 0..max_pos {
                let u = data.thread_events_vec[t][pos];
                let v = data.thread_events_vec[t][pos + 1];
                add_edge(u, v);
            }
        }
    }

    // 2. Causal handoff & Read-From edges
    for &e_orig in &ideal_nodes {
        for &p_orig in &data.causal_preds[e_orig] {
            add_edge(p_orig, e_orig);
        }
        if let Some(w_orig) = data.rf_pred[e_orig] {
            add_edge(w_orig, e_orig);
        }
    }

    // 3. Coherence / anti-dependency edges on each variable in I
    for (res, reads) in &data.var_reads {
        let writes = match data.var_writes.get(res) {
            Some(w) => w,
            None => continue,
        };
        let writes_in_i: Vec<usize> = writes
            .iter()
            .copied()
            .filter(|&w| in_ideal(data, w, &frontier))
            .collect();
        if writes_in_i.is_empty() {
            continue;
        }
        for &r in reads {
            if !in_ideal(data, r, &frontier) {
                continue;
            }
            match data.rf_pred[r] {
                Some(w) => {
                    for &w2 in &writes_in_i {
                        if w2 != w {
                            if w2 < w {
                                add_edge(w2, w);
                            } else if w2 > r {
                                add_edge(r, w2);
                            }
                        }
                    }
                }
                None => {
                    for &w2 in &writes_in_i {
                        add_edge(r, w2);
                    }
                }
            }
        }
    }

    // 4. Sync-preserving lock edges
    for cs_ids in data.locks_cs.values() {
        let mut prev_rel: Option<usize> = None;
        for &cs_id in cs_ids {
            let cs = &data.critical_sections[cs_id];
            if !in_ideal(data, cs.acq_idx, &frontier) {
                continue;
            }
            if let Some(rel_prev) = prev_rel {
                add_edge(rel_prev, cs.acq_idx);
            }
            prev_rel = cs.rel_idx;
        }
    }

    // Deterministic Kahn's topological sort breaking ties by original trace index
    let mut heap: BinaryHeap<Reverse<usize>> = BinaryHeap::new();
    for (local, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            heap.push(Reverse(local));
        }
    }

    let mut witness_event_indices = Vec::with_capacity(m);
    while let Some(Reverse(u)) = heap.pop() {
        witness_event_indices.push(ideal_nodes[u]);
        for &v in &adj[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                heap.push(Reverse(v));
            }
        }
    }

    if witness_event_indices.len() != m {
        return None;
    }

    let witness_schedule_tids: Vec<String> = witness_event_indices
        .iter()
        .map(|&idx| data.events[idx].tid.clone())
        .collect();

    let diverge_pos = witness_event_indices
        .iter()
        .enumerate()
        .find(|&(k, &ev_idx)| ev_idx != k)
        .map(|(k, _)| k);

    let (fork_step, forced_tid) = match diverge_pos {
        Some(k) => {
            let step = if k == 0 { 0 } else { data.events[k - 1].step };
            (step, data.events[witness_event_indices[k]].tid.clone())
        }
        None => {
            let step = if m == 0 {
                0
            } else {
                data.events[m - 1].step
            };
            (step, data.events[j].tid.clone())
        }
    };

    Some(RaceWitnessPrefix {
        fork_step,
        forced_tid,
        witness_event_indices,
        witness_schedule_tids,
    })
}

/// Runs Sync-Preserving predictive race detection (SyncP, POPL '21) over `events`.
pub fn detect_syncp_races(events: &[CanonicalEvent]) -> SyncPReport {
    let mut report = SyncPReport::default();
    if events.is_empty() {
        return report;
    }

    let data = preprocess_syncp_trace(events);

    for (res, accesses) in &data.var_accesses {
        for a_pos in 0..accesses.len() {
            let i = accesses[a_pos];
            for &j in &accesses[(a_pos + 1)..] {
                if events[i].tid == events[j].tid {
                    continue;
                }
                let kind = match (events[i].kind, events[j].kind) {
                    (EventKind::MemWrite, EventKind::MemWrite) => RaceKind::WriteWrite,
                    (EventKind::MemRead, EventKind::MemWrite) => RaceKind::ReadWrite,
                    (EventKind::MemWrite, EventKind::MemRead) => RaceKind::WriteRead,
                    _ => continue,
                };

                report.pairs_checked += 1;

                if data.held_locks[i].intersection(&data.held_locks[j]).next().is_some() {
                    report.pairs_pruned_common_lock += 1;
                    continue;
                }

                let Some(witness) = build_syncp_witness(&data, i, j) else {
                    report.pairs_pruned_causal += 1;
                    continue;
                };

                let ti = data.tid_idx[i];
                let hidden_from_hb = data.event_vc[i][ti] <= data.event_vc[j][ti];

                report.races.push(SyncPRace {
                    res: res.clone(),
                    kind,
                    first_index: i,
                    second_index: j,
                    first_step: events[i].step,
                    second_step: events[j].step,
                    first_tid: events[i].tid.clone(),
                    second_tid: events[j].tid.clone(),
                    first_loc: events[i].loc.clone(),
                    second_loc: events[j].loc.clone(),
                    hidden_from_hb,
                    witness,
                });
            }
        }
    }

    report
        .races
        .sort_by_key(|r| (r.first_index, r.second_index));
    report
}

// ============================================================================
// 2. OSR (ICSE '24) — Ownership-State-Race Detector
// ============================================================================

/// Resource ownership state tracked by the OSR state machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnershipStateKind {
    /// Resource has not yet been accessed.
    Unowned,
    /// Resource is exclusively owned by a single thread (or cleanly transferred via HB).
    Exclusive,
    /// Resource has been concurrently read by multiple threads without concurrent writes.
    ReadShared,
    /// Resource is accessed by multiple threads with at least one write.
    SharedMutable,
}

/// Classification of a race detected by OSR.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsrRaceKind {
    /// Conflicting access against an `Exclusive` resource without HB-transfer or common lock.
    OwnershipViolation,
    /// Conflicting write against a prior write in `SharedMutable` state.
    SharedWriteWrite,
    /// Conflicting read/write against a prior access in `ReadShared` or `SharedMutable` state.
    SharedReadWrite,
}

/// A data race emitted by the OSR detector.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OsrRace {
    /// Shared memory resource name.
    pub res: String,
    /// Kind of ownership/sharing violation.
    pub kind: OsrRaceKind,
    /// Resource ownership state immediately prior to the racing access.
    pub prior_state: OwnershipStateKind,
    /// Step of the earlier conflicting access.
    pub first_step: u64,
    /// Step of the current conflicting access.
    pub second_step: u64,
    /// Thread ID of the earlier access.
    pub first_tid: String,
    /// Thread ID of the current access.
    pub second_tid: String,
    /// Source location of the earlier access.
    pub first_loc: String,
    /// Source location of the current access.
    pub second_loc: String,
}

/// Summary report returned by [`detect_osr_races`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OsrReport {
    /// Detected ownership/sharing races in trace order.
    pub races: Vec<OsrRace>,
    /// Number of causal ownership transfers observed (spawn, join, one-shot handoff).
    pub ownership_transfers: usize,
    /// Final ownership state of every accessed memory resource.
    pub final_states: BTreeMap<String, OwnershipStateKind>,
}

#[derive(Clone, Debug)]
struct OsrAccessRecord {
    tid_idx: usize,
    tid: String,
    clock: u64,
    step: u64,
    loc: String,
    locks: BTreeSet<String>,
}

#[derive(Clone, Debug, Default)]
struct OsrResourceState {
    kind: Option<OwnershipStateKind>,
    owner: Option<usize>,
    last_write: Option<OsrAccessRecord>,
    last_reads: BTreeMap<usize, OsrAccessRecord>,
}

impl OsrResourceState {
    fn state_kind(&self) -> OwnershipStateKind {
        self.kind.unwrap_or(OwnershipStateKind::Unowned)
    }
}

fn osr_hb_dominates(prior: &OsrAccessRecord, curr_tid: usize, curr_vc: &[u64]) -> bool {
    prior.tid_idx == curr_tid || curr_vc[prior.tid_idx] >= prior.clock
}

fn osr_has_common_lock(prior: &OsrAccessRecord, curr_locks: &BTreeSet<String>) -> bool {
    prior.locks.intersection(curr_locks).next().is_some()
}

fn merge_vc(dst: &mut [u64], src: &[u64]) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        if s > *d {
            *d = s;
        }
    }
}

/// Runs single-pass $O(|E|)$ Ownership-State-Race detection (OSR, ICSE '24) over `events`.
pub fn detect_osr_races(events: &[CanonicalEvent]) -> OsrReport {
    let mut report = OsrReport::default();
    if events.is_empty() {
        return report;
    }

    let mut tid_map: BTreeMap<String, usize> = BTreeMap::new();
    let mut known_tids: HashSet<&str> = HashSet::new();
    for ev in events {
        known_tids.insert(ev.tid.as_str());
        if ev.kind == EventKind::ThreadCreate && !ev.res.is_empty() {
            known_tids.insert(ev.res.as_str());
        }
    }
    let mut register_tid = |tid: &str| -> usize {
        if let Some(&id) = tid_map.get(tid) {
            id
        } else {
            let id = tid_map.len();
            tid_map.insert(tid.to_string(), id);
            id
        }
    };
    for ev in events {
        register_tid(&ev.tid);
        if ev.kind == EventKind::ThreadCreate && !ev.res.is_empty() {
            register_tid(&ev.res);
        }
    }
    let num_threads = tid_map.len();

    let mut vc: Vec<Vec<u64>> = vec![vec![0u64; num_threads]; num_threads];
    let mut held_locks: Vec<BTreeSet<String>> = vec![BTreeSet::new(); num_threads];
    let mut lock_depth: HashMap<(usize, String), usize> = HashMap::new();
    let mut spawn_vc: HashMap<usize, Vec<u64>> = HashMap::new();
    let mut end_vc: HashMap<usize, Vec<u64>> = HashMap::new();
    let mut one_shot_vc: HashMap<String, Vec<u64>> = HashMap::new();
    let mut queue_vc: HashMap<String, VecDeque<(usize, Vec<u64>)>> = HashMap::new();
    let mut res_states: BTreeMap<String, OsrResourceState> = BTreeMap::new();

    for ev in events {
        let t = tid_map[ev.tid.as_str()];

        // Apply incoming causal ownership-transfer merges before incrementing thread clock
        if ev.kind == EventKind::ThreadStart {
            if let Some(sv) = spawn_vc.remove(&t) {
                merge_vc(&mut vc[t], &sv);
            }
        }
        if let Some(child_tid) = extract_join_child(ev, &known_tids) {
            if let Some(&child_t) = tid_map.get(child_tid) {
                if let Some(evc) = end_vc.get(&child_t) {
                    merge_vc(&mut vc[t], evc);
                    report.ownership_transfers += 1;
                }
            }
        }
        if is_one_shot_acquire_op(ev) && !ev.res.is_empty() {
            let op_lower = ev.op.to_ascii_lowercase();
            if is_queue_op(&op_lower, &ev.res) {
                if let Some(q) = queue_vc.get_mut(&ev.res) {
                    if let Some((sender_t, sv)) = q.pop_front() {
                        merge_vc(&mut vc[t], &sv);
                        if sender_t != t {
                            report.ownership_transfers += 1;
                        }
                    }
                }
            } else if let Some(sv) = one_shot_vc.get(&ev.res) {
                merge_vc(&mut vc[t], sv);
                report.ownership_transfers += 1;
            }
        }

        // Advance thread local clock
        vc[t][t] += 1;

        // Track outgoing ownership transfers and mutex locksets
        match ev.kind {
            EventKind::ThreadCreate if !ev.res.is_empty() => {
                if let Some(&child_t) = tid_map.get(ev.res.as_str()) {
                    spawn_vc.insert(child_t, vc[t].clone());
                    report.ownership_transfers += 1;
                }
            }
            EventKind::ThreadEnd => {
                end_vc.insert(t, vc[t].clone());
            }
            _ => {}
        }

        if is_one_shot_release_op(ev) && !ev.res.is_empty() {
            let op_lower = ev.op.to_ascii_lowercase();
            if is_queue_op(&op_lower, &ev.res) {
                queue_vc
                    .entry(ev.res.clone())
                    .or_default()
                    .push_back((t, vc[t].clone()));
            } else {
                let entry = one_shot_vc
                    .entry(ev.res.clone())
                    .or_insert_with(|| vec![0u64; num_threads]);
                merge_vc(entry, &vc[t]);
            }
        } else if is_mutex_acquire(ev, &known_tids) {
            let key = (t, ev.res.clone());
            let d = lock_depth.entry(key).or_insert(0);
            if *d == 0 {
                held_locks[t].insert(ev.res.clone());
            }
            *d += 1;
        } else if is_mutex_release(ev) {
            let key = (t, ev.res.clone());
            if let Some(d) = lock_depth.get_mut(&key) {
                if *d > 0 {
                    *d -= 1;
                    if *d == 0 {
                        held_locks[t].remove(&ev.res);
                    }
                }
            }
        }

        // Memory access state machine
        if ev.res.is_empty() || !matches!(ev.kind, EventKind::MemRead | EventKind::MemWrite) {
            continue;
        }
        let is_write = ev.kind == EventKind::MemWrite;
        let curr_record = OsrAccessRecord {
            tid_idx: t,
            tid: ev.tid.clone(),
            clock: vc[t][t],
            step: ev.step,
            loc: ev.loc.clone(),
            locks: held_locks[t].clone(),
        };

        let st = res_states.entry(ev.res.clone()).or_default();
        let prior_state = st.state_kind();

        match prior_state {
            OwnershipStateKind::Unowned => {
                st.kind = Some(OwnershipStateKind::Exclusive);
                st.owner = Some(t);
            }
            OwnershipStateKind::Exclusive => {
                let owner = st.owner.unwrap_or(t);
                if owner == t {
                    // Same owner continues exclusive access
                } else {
                    // Check HB dominance over prior accesses of the previous owner
                    let prior_write_conflict = st
                        .last_write
                        .as_ref()
                        .filter(|w| w.tid_idx != t && !osr_hb_dominates(w, t, &vc[t]));
                    let prior_read_non_hb = st
                        .last_reads
                        .values()
                        .find(|r| r.tid_idx != t && !osr_hb_dominates(r, t, &vc[t]));

                    if is_write {
                        let racing_prior = prior_write_conflict.or(prior_read_non_hb);
                        if let Some(prior) = racing_prior {
                            if osr_has_common_lock(prior, &held_locks[t]) {
                                st.kind = Some(OwnershipStateKind::SharedMutable);
                                st.owner = None;
                            } else {
                                report.races.push(OsrRace {
                                    res: ev.res.clone(),
                                    kind: OsrRaceKind::OwnershipViolation,
                                    prior_state,
                                    first_step: prior.step,
                                    second_step: ev.step,
                                    first_tid: prior.tid.clone(),
                                    second_tid: ev.tid.clone(),
                                    first_loc: prior.loc.clone(),
                                    second_loc: ev.loc.clone(),
                                });
                                st.kind = Some(OwnershipStateKind::SharedMutable);
                                st.owner = None;
                            }
                        } else {
                            // Clean HB-ordered ownership transfer
                            st.kind = Some(OwnershipStateKind::Exclusive);
                            st.owner = Some(t);
                            st.last_reads.clear();
                            st.last_write = None;
                        }
                    } else if let Some(prior_w) = prior_write_conflict {
                        if osr_has_common_lock(prior_w, &held_locks[t]) {
                            st.kind = Some(OwnershipStateKind::SharedMutable);
                            st.owner = None;
                        } else {
                            report.races.push(OsrRace {
                                res: ev.res.clone(),
                                kind: OsrRaceKind::OwnershipViolation,
                                prior_state,
                                first_step: prior_w.step,
                                second_step: ev.step,
                                first_tid: prior_w.tid.clone(),
                                second_tid: ev.tid.clone(),
                                first_loc: prior_w.loc.clone(),
                                second_loc: ev.loc.clone(),
                            });
                            st.kind = Some(OwnershipStateKind::SharedMutable);
                            st.owner = None;
                        }
                    } else if prior_read_non_hb.is_some() {
                        // Concurrent read without prior write: transition cleanly to ReadShared
                        st.kind = Some(OwnershipStateKind::ReadShared);
                        st.owner = None;
                    } else {
                        // Clean HB-ordered ownership transfer
                        st.kind = Some(OwnershipStateKind::Exclusive);
                        st.owner = Some(t);
                        st.last_reads.clear();
                        st.last_write = None;
                    }
                }
            }
            OwnershipStateKind::ReadShared => {
                if is_write {
                    let mut all_hb = true;
                    let mut race_candidate: Option<&OsrAccessRecord> = None;

                    if let Some(w) = st.last_write.as_ref().filter(|w| w.tid_idx != t) {
                        if !osr_hb_dominates(w, t, &vc[t]) {
                            all_hb = false;
                            if !osr_has_common_lock(w, &held_locks[t]) {
                                race_candidate = Some(w);
                            }
                        }
                    }
                    if race_candidate.is_none() {
                        for r in st.last_reads.values().filter(|r| r.tid_idx != t) {
                            if !osr_hb_dominates(r, t, &vc[t]) {
                                all_hb = false;
                                if !osr_has_common_lock(r, &held_locks[t]) {
                                    race_candidate = Some(r);
                                    break;
                                }
                            }
                        }
                    }

                    if let Some(prior) = race_candidate {
                        report.races.push(OsrRace {
                            res: ev.res.clone(),
                            kind: OsrRaceKind::SharedReadWrite,
                            prior_state,
                            first_step: prior.step,
                            second_step: ev.step,
                            first_tid: prior.tid.clone(),
                            second_tid: ev.tid.clone(),
                            first_loc: prior.loc.clone(),
                            second_loc: ev.loc.clone(),
                        });
                        st.kind = Some(OwnershipStateKind::SharedMutable);
                    } else if all_hb {
                        st.kind = Some(OwnershipStateKind::Exclusive);
                        st.owner = Some(t);
                        st.last_reads.clear();
                        st.last_write = None;
                    } else {
                        st.kind = Some(OwnershipStateKind::SharedMutable);
                    }
                } else if let Some(prior_w) = st
                    .last_write
                    .as_ref()
                    .filter(|w| w.tid_idx != t && !osr_hb_dominates(w, t, &vc[t]))
                {
                    if !osr_has_common_lock(prior_w, &held_locks[t]) {
                        report.races.push(OsrRace {
                            res: ev.res.clone(),
                            kind: OsrRaceKind::SharedReadWrite,
                            prior_state,
                            first_step: prior_w.step,
                            second_step: ev.step,
                            first_tid: prior_w.tid.clone(),
                            second_tid: ev.tid.clone(),
                            first_loc: prior_w.loc.clone(),
                            second_loc: ev.loc.clone(),
                        });
                    }
                    st.kind = Some(OwnershipStateKind::SharedMutable);
                }
            }
            OwnershipStateKind::SharedMutable => {
                if is_write {
                    let mut all_hb = true;
                    let mut emitted = false;

                    if let Some(w) = st.last_write.as_ref().filter(|w| w.tid_idx != t) {
                        if !osr_hb_dominates(w, t, &vc[t]) {
                            all_hb = false;
                            if !osr_has_common_lock(w, &held_locks[t]) {
                                report.races.push(OsrRace {
                                    res: ev.res.clone(),
                                    kind: OsrRaceKind::SharedWriteWrite,
                                    prior_state,
                                    first_step: w.step,
                                    second_step: ev.step,
                                    first_tid: w.tid.clone(),
                                    second_tid: ev.tid.clone(),
                                    first_loc: w.loc.clone(),
                                    second_loc: ev.loc.clone(),
                                });
                                emitted = true;
                            }
                        }
                    }
                    if !emitted {
                        for r in st.last_reads.values().filter(|r| r.tid_idx != t) {
                            if !osr_hb_dominates(r, t, &vc[t]) {
                                all_hb = false;
                                if !osr_has_common_lock(r, &held_locks[t]) {
                                    report.races.push(OsrRace {
                                        res: ev.res.clone(),
                                        kind: OsrRaceKind::SharedReadWrite,
                                        prior_state,
                                        first_step: r.step,
                                        second_step: ev.step,
                                        first_tid: r.tid.clone(),
                                        second_tid: ev.tid.clone(),
                                        first_loc: r.loc.clone(),
                                        second_loc: ev.loc.clone(),
                                    });
                                    break;
                                }
                            }
                        }
                    }

                    if all_hb
                        && st
                            .last_reads
                            .values()
                            .filter(|r| r.tid_idx != t)
                            .all(|r| osr_hb_dominates(r, t, &vc[t]))
                    {
                        st.kind = Some(OwnershipStateKind::Exclusive);
                        st.owner = Some(t);
                        st.last_reads.clear();
                        st.last_write = None;
                    }
                } else if let Some(w) = st
                    .last_write
                    .as_ref()
                    .filter(|w| w.tid_idx != t && !osr_hb_dominates(w, t, &vc[t]))
                {
                    if !osr_has_common_lock(w, &held_locks[t]) {
                        report.races.push(OsrRace {
                            res: ev.res.clone(),
                            kind: OsrRaceKind::SharedReadWrite,
                            prior_state,
                            first_step: w.step,
                            second_step: ev.step,
                            first_tid: w.tid.clone(),
                            second_tid: ev.tid.clone(),
                            first_loc: w.loc.clone(),
                            second_loc: ev.loc.clone(),
                        });
                    }
                }
            }
        }

        if is_write {
            st.last_write = Some(curr_record);
        } else {
            st.last_reads.insert(t, curr_record);
        }
    }

    for (res, st) in res_states {
        report.final_states.insert(res, st.state_kind());
    }

    report
}

// ============================================================================
// 3. AeroDrome — Single-Trace Atomicity Violation Detector
// ============================================================================

/// Non-serializable interleaving pattern detected by AeroDrome.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AtomicityPattern {
    /// Atomic read -> remote write -> atomic read (unrepeatable read).
    ReadWriteRead,
    /// Atomic write -> remote read -> atomic write (dirty/stale intermediate read).
    WriteReadWrite,
    /// Atomic read -> remote write -> atomic write (lost update).
    ReadWriteWrite,
    /// Atomic write -> remote write -> atomic read (lost update observed).
    WriteWriteRead,
    /// Multi-variable conflict cycle across transactions (`T_a -> T_b -> T_a`).
    MultiVarCycle,
}

/// An atomicity violation detected in a single execution trace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AtomicityViolation {
    /// Non-serializable pattern observed.
    pub pattern: AtomicityPattern,
    /// Primary shared resource involved.
    pub res: String,
    /// Secondary shared resource involved (present for [`AtomicityPattern::MultiVarCycle`]).
    pub secondary_res: Option<String>,
    /// Thread whose transaction's atomicity was violated.
    pub atomic_tid: String,
    /// Thread whose operations interleaved into the transaction.
    pub interleaving_tid: String,
    /// Monotonic transaction ID of the violated transaction.
    pub transaction_id: u64,
    /// Ordered step numbers of the events forming the violation.
    pub steps: Vec<u64>,
    /// Source locations corresponding to `steps`.
    pub locations: Vec<String>,
}

/// Summary report returned by [`detect_atomicity_violations`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AeroDromeReport {
    /// Atomicity violations detected across the trace.
    pub violations: Vec<AtomicityViolation>,
    /// Number of atomic transactions (outermost critical sections or explicit atomic blocks) analyzed.
    pub transactions_analyzed: usize,
}

#[derive(Clone, Debug)]
struct AccessSnapshot {
    is_write: bool,
    step: u64,
    loc: String,
}

#[derive(Clone, Debug)]
struct RemoteInterleaving {
    tid: String,
    is_write: bool,
    step: u64,
    loc: String,
}

#[derive(Clone, Debug)]
struct ActiveTxState {
    tx_id: u64,
    node_id: usize,
    tid: String,
    lock_depth: usize,
    explicit_depth: usize,
    per_var: HashMap<String, (AccessSnapshot, Option<RemoteInterleaving>)>,
}

#[derive(Clone, Debug)]
struct GraphEdge {
    to: usize,
    res: Option<String>,
    remote_tid: Option<String>,
    src_step: u64,
    dst_step: u64,
    src_loc: String,
    dst_loc: String,
}

#[derive(Clone, Debug)]
struct TxGraphNode {
    tid: String,
    is_real: bool,
    tx_id: u64,
}

fn is_explicit_atomic_begin(ev: &CanonicalEvent) -> bool {
    let op = ev.op.to_ascii_lowercase();
    op.contains("atomic_begin") || op.contains("tx_begin")
}

fn is_explicit_atomic_end(ev: &CanonicalEvent) -> bool {
    let op = ev.op.to_ascii_lowercase();
    op.contains("atomic_end") || op.contains("tx_end")
}

/// Finds a path from `start` to `goal` in the transaction conflict graph, returning edges along it.
fn find_graph_path(adj: &[Vec<GraphEdge>], start: usize, goal: usize) -> Option<Vec<GraphEdge>> {
    if adj[start].is_empty() {
        return None;
    }
    let n = adj.len();
    let mut visited = vec![false; n];
    let mut parent: Vec<Option<(usize, GraphEdge)>> = vec![None; n];
    let mut queue = VecDeque::new();
    visited[start] = true;
    queue.push_back(start);

    while let Some(u) = queue.pop_front() {
        for edge in &adj[u] {
            let v = edge.to;
            if visited[v] {
                continue;
            }
            visited[v] = true;
            parent[v] = Some((u, edge.clone()));
            if v == goal {
                let mut path = Vec::new();
                let mut cur = goal;
                while let Some((prev, e)) = parent[cur].clone() {
                    path.push(e);
                    cur = prev;
                }
                path.reverse();
                return Some(path);
            }
            queue.push_back(v);
        }
    }
    None
}

/// Runs linear-time single-trace atomicity violation detection (AeroDrome) over `events`.
pub fn detect_atomicity_violations(events: &[CanonicalEvent]) -> AeroDromeReport {
    let mut report = AeroDromeReport::default();
    if events.is_empty() {
        return report;
    }

    let mut known_tids: HashSet<&str> = HashSet::new();
    for ev in events {
        known_tids.insert(ev.tid.as_str());
        if ev.kind == EventKind::ThreadCreate && !ev.res.is_empty() {
            known_tids.insert(ev.res.as_str());
        }
    }

    let mut next_tx_id: u64 = 1;
    let mut active_txs: BTreeMap<String, ActiveTxState> = BTreeMap::new();

    // Multi-variable conflict graph state
    let mut nodes: Vec<TxGraphNode> = Vec::new();
    let mut adj: Vec<Vec<GraphEdge>> = Vec::new();
    let mut last_node_on_tid: HashMap<String, (usize, u64, String)> = HashMap::new();
    let mut last_write_on_var: HashMap<String, (usize, String, u64, String)> = HashMap::new();
    let mut readers_on_var: HashMap<String, Vec<(usize, String, u64, String)>> = HashMap::new();
    let mut seen_cycles: HashSet<(u64, String, String)> = HashSet::new();

    let alloc_node = |tid: &str,
                      is_real: bool,
                      tx_id: u64,
                      nodes: &mut Vec<TxGraphNode>,
                      adj: &mut Vec<Vec<GraphEdge>>|
     -> usize {
        let id = nodes.len();
        nodes.push(TxGraphNode {
            tid: tid.to_string(),
            is_real,
            tx_id,
        });
        adj.push(Vec::new());
        id
    };

    for ev in events {
        let tid = &ev.tid;

        // Transaction boundary handling
        if is_explicit_atomic_begin(ev) {
            if let Some(tx) = active_txs.get_mut(tid) {
                tx.explicit_depth += 1;
            } else {
                let tx_id = next_tx_id;
                next_tx_id += 1;
                report.transactions_analyzed += 1;
                let node_id = alloc_node(tid, true, tx_id, &mut nodes, &mut adj);
                if let Some((prev_node, prev_step, prev_loc)) = last_node_on_tid.get(tid) {
                    if *prev_node != node_id {
                        adj[*prev_node].push(GraphEdge {
                            to: node_id,
                            res: None,
                            remote_tid: None,
                            src_step: *prev_step,
                            dst_step: ev.step,
                            src_loc: prev_loc.clone(),
                            dst_loc: ev.loc.clone(),
                        });
                    }
                }
                last_node_on_tid.insert(tid.clone(), (node_id, ev.step, ev.loc.clone()));
                active_txs.insert(
                    tid.clone(),
                    ActiveTxState {
                        tx_id,
                        node_id,
                        tid: tid.clone(),
                        lock_depth: 0,
                        explicit_depth: 1,
                        per_var: HashMap::new(),
                    },
                );
            }
            continue;
        }

        if is_explicit_atomic_end(ev) {
            let close = if let Some(tx) = active_txs.get_mut(tid) {
                tx.explicit_depth = tx.explicit_depth.saturating_sub(1);
                tx.explicit_depth == 0 && tx.lock_depth == 0
            } else {
                false
            };
            if close {
                active_txs.remove(tid);
            }
            continue;
        }

        if is_mutex_acquire(ev, &known_tids) {
            if let Some(tx) = active_txs.get_mut(tid) {
                tx.lock_depth += 1;
            } else {
                let tx_id = next_tx_id;
                next_tx_id += 1;
                report.transactions_analyzed += 1;
                let node_id = alloc_node(tid, true, tx_id, &mut nodes, &mut adj);
                if let Some((prev_node, prev_step, prev_loc)) = last_node_on_tid.get(tid) {
                    if *prev_node != node_id {
                        adj[*prev_node].push(GraphEdge {
                            to: node_id,
                            res: None,
                            remote_tid: None,
                            src_step: *prev_step,
                            dst_step: ev.step,
                            src_loc: prev_loc.clone(),
                            dst_loc: ev.loc.clone(),
                        });
                    }
                }
                last_node_on_tid.insert(tid.clone(), (node_id, ev.step, ev.loc.clone()));
                active_txs.insert(
                    tid.clone(),
                    ActiveTxState {
                        tx_id,
                        node_id,
                        tid: tid.clone(),
                        lock_depth: 1,
                        explicit_depth: 0,
                        per_var: HashMap::new(),
                    },
                );
            }
            continue;
        }

        if is_mutex_release(ev) {
            let close = if let Some(tx) = active_txs.get_mut(tid) {
                tx.lock_depth = tx.lock_depth.saturating_sub(1);
                tx.lock_depth == 0 && tx.explicit_depth == 0
            } else {
                false
            };
            if close {
                active_txs.remove(tid);
            }
            continue;
        }

        if ev.res.is_empty() || !matches!(ev.kind, EventKind::MemRead | EventKind::MemWrite) {
            continue;
        }

        let is_write = ev.kind == EventKind::MemWrite;

        // 1. Single-variable 3-event non-serializable pattern detection
        if let Some(tx) = active_txs.get_mut(tid) {
            if let Some((first, inter_opt)) = tx.per_var.get_mut(&ev.res) {
                if let Some(inter) = inter_opt.take() {
                    let pattern = match (first.is_write, inter.is_write, is_write) {
                        (false, true, false) => Some(AtomicityPattern::ReadWriteRead),
                        (true, false, true) => Some(AtomicityPattern::WriteReadWrite),
                        (false, true, true) => Some(AtomicityPattern::ReadWriteWrite),
                        (true, true, false) => Some(AtomicityPattern::WriteWriteRead),
                        _ => None,
                    };
                    if let Some(pattern) = pattern {
                        report.violations.push(AtomicityViolation {
                            pattern,
                            res: ev.res.clone(),
                            secondary_res: None,
                            atomic_tid: tx.tid.clone(),
                            interleaving_tid: inter.tid,
                            transaction_id: tx.tx_id,
                            steps: vec![first.step, inter.step, ev.step],
                            locations: vec![first.loc.clone(), inter.loc, ev.loc.clone()],
                        });
                    }
                    *first = AccessSnapshot {
                        is_write,
                        step: ev.step,
                        loc: ev.loc.clone(),
                    };
                } else {
                    *first = AccessSnapshot {
                        is_write,
                        step: ev.step,
                        loc: ev.loc.clone(),
                    };
                }
            } else {
                tx.per_var.insert(
                    ev.res.clone(),
                    (
                        AccessSnapshot {
                            is_write,
                            step: ev.step,
                            loc: ev.loc.clone(),
                        },
                        None,
                    ),
                );
            }
        }

        // Notify active transactions on OTHER threads of potential single-variable interleaving
        for (other_tid, other_tx) in active_txs.iter_mut() {
            if other_tid == tid {
                continue;
            }
            if let Some((first, inter_opt)) = other_tx.per_var.get_mut(&ev.res) {
                if inter_opt.is_none() && (first.is_write || is_write) {
                    *inter_opt = Some(RemoteInterleaving {
                        tid: tid.clone(),
                        is_write,
                        step: ev.step,
                        loc: ev.loc.clone(),
                    });
                }
            }
        }

        // 2. Multi-variable transaction conflict graph cycle detection
        let curr_node = if let Some(tx) = active_txs.get(tid) {
            tx.node_id
        } else {
            let node_id = alloc_node(tid, false, 0, &mut nodes, &mut adj);
            if let Some((prev_node, prev_step, prev_loc)) = last_node_on_tid.get(tid) {
                if *prev_node != node_id {
                    adj[*prev_node].push(GraphEdge {
                        to: node_id,
                        res: None,
                        remote_tid: None,
                        src_step: *prev_step,
                        dst_step: ev.step,
                        src_loc: prev_loc.clone(),
                        dst_loc: ev.loc.clone(),
                    });
                }
            }
            last_node_on_tid.insert(tid.clone(), (node_id, ev.step, ev.loc.clone()));
            node_id
        };

        let mut new_conflict_edges: Vec<(usize, GraphEdge)> = Vec::new();
        if is_write {
            if let Some(readers) = readers_on_var.get_mut(&ev.res) {
                for (r_node, r_tid, r_step, r_loc) in readers.drain(..) {
                    if r_node != curr_node && &r_tid != tid {
                        new_conflict_edges.push((
                            r_node,
                            GraphEdge {
                                to: curr_node,
                                res: Some(ev.res.clone()),
                                remote_tid: Some(r_tid),
                                src_step: r_step,
                                dst_step: ev.step,
                                src_loc: r_loc,
                                dst_loc: ev.loc.clone(),
                            },
                        ));
                    }
                }
            }
            if let Some((w_node, w_tid, w_step, w_loc)) = last_write_on_var.get(&ev.res) {
                if *w_node != curr_node && w_tid != tid {
                    new_conflict_edges.push((
                        *w_node,
                        GraphEdge {
                            to: curr_node,
                            res: Some(ev.res.clone()),
                            remote_tid: Some(w_tid.clone()),
                            src_step: *w_step,
                            dst_step: ev.step,
                            src_loc: w_loc.clone(),
                            dst_loc: ev.loc.clone(),
                        },
                    ));
                }
            }
            last_write_on_var.insert(
                ev.res.clone(),
                (curr_node, tid.clone(), ev.step, ev.loc.clone()),
            );
        } else {
            if let Some((w_node, w_tid, w_step, w_loc)) = last_write_on_var.get(&ev.res) {
                if *w_node != curr_node && w_tid != tid {
                    new_conflict_edges.push((
                        *w_node,
                        GraphEdge {
                            to: curr_node,
                            res: Some(ev.res.clone()),
                            remote_tid: Some(w_tid.clone()),
                            src_step: *w_step,
                            dst_step: ev.step,
                            src_loc: w_loc.clone(),
                            dst_loc: ev.loc.clone(),
                        },
                    ));
                }
            }
            readers_on_var
                .entry(ev.res.clone())
                .or_default()
                .push((curr_node, tid.clone(), ev.step, ev.loc.clone()));
        }

        for (src, edge) in new_conflict_edges {
            let dst = edge.to;
            adj[src].push(edge.clone());

            if nodes[dst].is_real {
                if let Some(path) = find_graph_path(&adj, dst, src) {
                    let mut full_cycle = path;
                    full_cycle.push(edge);

                    let mut vars: Vec<String> = Vec::new();
                    for e in &full_cycle {
                        if let Some(ref r) = e.res {
                            if !vars.contains(r) {
                                vars.push(r.clone());
                            }
                        }
                    }

                    if vars.len() >= 2 {
                        let primary = vars[0].clone();
                        let secondary = vars[1].clone();
                        let key = (nodes[dst].tx_id, primary.clone(), secondary.clone());
                        if seen_cycles.insert(key) {
                            let interleaving_tid = full_cycle
                                .iter()
                                .find_map(|e| {
                                    e.remote_tid
                                        .as_ref()
                                        .filter(|t| *t != &nodes[dst].tid)
                                        .cloned()
                                })
                                .unwrap_or_else(|| nodes[src].tid.clone());

                            let mut steps = Vec::new();
                            let mut locations = Vec::new();
                            for e in &full_cycle {
                                if e.res.is_some() {
                                    if steps.last() != Some(&e.src_step) {
                                        steps.push(e.src_step);
                                        locations.push(e.src_loc.clone());
                                    }
                                    if steps.last() != Some(&e.dst_step) {
                                        steps.push(e.dst_step);
                                        locations.push(e.dst_loc.clone());
                                    }
                                }
                            }

                            report.violations.push(AtomicityViolation {
                                pattern: AtomicityPattern::MultiVarCycle,
                                res: primary,
                                secondary_res: Some(secondary),
                                atomic_tid: nodes[dst].tid.clone(),
                                interleaving_tid,
                                transaction_id: nodes[dst].tx_id,
                                steps,
                                locations,
                            });
                        }
                    }
                }
            }
        }
    }

    report
}

// ============================================================================
// 4. POS (Partial Order Sampling) Priority Assigner
// ============================================================================

/// Descriptor of a currently runnable thread step for POS scheduling.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PosRunnable {
    /// Thread ID of the runnable thread.
    pub tid: String,
    /// Shared resource about to be accessed, or `None` for a thread-local step.
    pub next_res: Option<String>,
    /// True if the next operation mutates `next_res`.
    pub is_write: bool,
    /// True if the next operation is a synchronization primitive.
    pub is_sync: bool,
}

/// Deterministic POS priority assignment recorded for an event in a trace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PosPriorityAssignment {
    /// Event step number.
    pub step: u64,
    /// Thread ID executing the event.
    pub tid: String,
    /// Shared resource name (or `"local"` for thread-local steps).
    pub resource: String,
    /// Equivalence class identifier (`write:<res>`, `read:<res>`, `sync:<res>`, or `local:<tid>`).
    pub equivalence_class: String,
    /// Priority assigned to `tid` at this step.
    pub priority: u64,
}

/// Deterministic seeded Partial-Order Sampling (POS) priority scheduler.
#[derive(Clone, Debug)]
pub struct PosScheduler {
    rng: SplitMix64,
    priorities: BTreeMap<String, u64>,
}

impl PosScheduler {
    /// Creates a new deterministic POS scheduler from `seed`.
    pub fn new(seed: u64) -> Self {
        Self {
            rng: SplitMix64::for_scheduler(seed ^ POS_SALT),
            priorities: BTreeMap::new(),
        }
    }

    /// Returns the currently assigned priority for `tid`, if any.
    pub fn priority_of(&self, tid: &str) -> Option<u64> {
        self.priorities.get(tid).copied()
    }

    /// Deterministically assigns missing priorities for runnable threads and chooses
    /// the thread with maximum `(priority, Reverse(tid))`.
    pub fn choose(&mut self, runnable: &[PosRunnable]) -> Option<String> {
        if runnable.is_empty() {
            return None;
        }
        let unique_tids: BTreeSet<&str> = runnable.iter().map(|r| r.tid.as_str()).collect();
        for &tid in &unique_tids {
            if !self.priorities.contains_key(tid) {
                let p = self.rng.next_u64();
                self.priorities.insert(tid.to_string(), p);
            }
        }
        unique_tids
            .into_iter()
            .max_by_key(|&tid| (self.priorities[tid], Reverse(tid)))
            .map(str::to_string)
    }

    /// Updates priorities after `executed` runs:
    /// - Preserves priorities when `executed` is thread-local (`next_res.is_none() && !is_sync`).
    /// - Re-rolls `executed.tid` and any conflicting thread in `other_runnable` otherwise.
    pub fn on_executed(&mut self, executed: &PosRunnable, other_runnable: &[PosRunnable]) {
        if executed.next_res.is_none() && !executed.is_sync {
            return;
        }

        let new_exec_prio = self.rng.next_u64();
        self.priorities.insert(executed.tid.clone(), new_exec_prio);

        let mut sorted_others: Vec<&PosRunnable> = other_runnable
            .iter()
            .filter(|r| r.tid != executed.tid)
            .collect();
        sorted_others.sort_by(|a, b| a.tid.cmp(&b.tid));
        sorted_others.dedup_by(|a, b| a.tid == b.tid);

        for other in sorted_others {
            let conflicts = match (&executed.next_res, &other.next_res) {
                (Some(r1), Some(r2)) if !r1.is_empty() && r1 == r2 => {
                    executed.is_sync || other.is_sync || executed.is_write || other.is_write
                }
                _ => false,
            };
            if conflicts {
                let p = self.rng.next_u64();
                self.priorities.insert(other.tid.clone(), p);
            }
        }
    }

    /// Deterministically assigns POS equivalence-class priorities across a recorded trace.
    pub fn assign_priorities_for_trace(
        seed: u64,
        events: &[CanonicalEvent],
    ) -> Vec<PosPriorityAssignment> {
        let mut sched = Self::new(seed);
        let mut assignments = Vec::with_capacity(events.len());
        let mut active_state: BTreeMap<String, PosRunnable> = BTreeMap::new();

        for ev in events {
            let is_write = ev.kind == EventKind::MemWrite;
            let is_sync = matches!(
                ev.kind,
                EventKind::SyncTry
                    | EventKind::SyncAcquire
                    | EventKind::SyncBlock
                    | EventKind::SyncRelease
                    | EventKind::ThreadCreate
                    | EventKind::ThreadStart
                    | EventKind::ThreadEnd
            );
            let next_res = if ev.res.is_empty() {
                None
            } else {
                Some(ev.res.clone())
            };

            let curr = PosRunnable {
                tid: ev.tid.clone(),
                next_res: next_res.clone(),
                is_write,
                is_sync,
            };

            if !sched.priorities.contains_key(&ev.tid) {
                let p = sched.rng.next_u64();
                sched.priorities.insert(ev.tid.clone(), p);
            }
            let priority = sched.priority_of(&ev.tid).unwrap_or(0);

            let resource = next_res.unwrap_or_else(|| "local".to_string());
            let equivalence_class = if is_write {
                format!("write:{resource}")
            } else if ev.kind == EventKind::MemRead {
                format!("read:{resource}")
            } else if is_sync {
                format!("sync:{resource}")
            } else {
                format!("local:{}", ev.tid)
            };

            assignments.push(PosPriorityAssignment {
                step: ev.step,
                tid: ev.tid.clone(),
                resource,
                equivalence_class,
                priority,
            });

            let others: Vec<PosRunnable> = active_state
                .iter()
                .filter(|(t, _)| *t != &ev.tid)
                .map(|(_, r)| r.clone())
                .collect();
            sched.on_executed(&curr, &others);

            if ev.kind == EventKind::ThreadEnd {
                active_state.remove(&ev.tid);
            } else {
                active_state.insert(ev.tid.clone(), curr);
            }
        }

        assignments
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_event(
        step: u64,
        tid: &str,
        kind: EventKind,
        op: &str,
        res: &str,
        loc: &str,
    ) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t: step * 10,
            tid: tid.to_string(),
            kind,
            op: op.to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: String::new(),
        }
    }

    #[test]
    fn syncp_detects_race_hidden_behind_unrelated_lock() {
        // T1: w(x); acq(L); rel(L)
        // T2: acq(L); rel(L); r(x)
        // HB orders w(x) -> r(x) through L, but SyncP discovers the witness putting T2's L before w(x).
        let events = vec![
            mk_event(0, "t1", EventKind::MemWrite, "write", "x", "A.java:10"),
            mk_event(1, "t1", EventKind::SyncAcquire, "lock", "L", "A.java:11"),
            mk_event(2, "t1", EventKind::SyncRelease, "unlock", "L", "A.java:12"),
            mk_event(3, "t2", EventKind::SyncAcquire, "lock", "L", "A.java:20"),
            mk_event(4, "t2", EventKind::SyncRelease, "unlock", "L", "A.java:21"),
            mk_event(5, "t2", EventKind::MemRead, "read", "x", "A.java:22"),
        ];

        let report = detect_syncp_races(&events);
        assert_eq!(report.races.len(), 1);
        let race = &report.races[0];
        assert_eq!(race.res, "x");
        assert_eq!(race.kind, RaceKind::WriteRead);
        assert_eq!(race.first_index, 0);
        assert_eq!(race.second_index, 5);
        assert_eq!(race.first_tid, "t1");
        assert_eq!(race.second_tid, "t2");
        assert!(race.hidden_from_hb, "expected race to be hidden from standard HB");
        assert_eq!(race.witness.forced_tid, "t2");
        assert_eq!(race.witness.fork_step, 0);
        assert_eq!(race.witness.witness_event_indices, vec![3, 4]);
        assert_eq!(
            race.witness.witness_schedule_tids,
            vec!["t2".to_string(), "t2".to_string()]
        );
    }

    #[test]
    fn syncp_zero_fp_when_protected_by_common_lock() {
        let events = vec![
            mk_event(0, "t1", EventKind::SyncAcquire, "lock", "L", "A.java:10"),
            mk_event(1, "t1", EventKind::MemWrite, "write", "x", "A.java:11"),
            mk_event(2, "t1", EventKind::SyncRelease, "unlock", "L", "A.java:12"),
            mk_event(3, "t2", EventKind::SyncAcquire, "lock", "L", "A.java:20"),
            mk_event(4, "t2", EventKind::MemRead, "read", "x", "A.java:21"),
            mk_event(5, "t2", EventKind::SyncRelease, "unlock", "L", "A.java:22"),
        ];

        let report = detect_syncp_races(&events);
        assert!(report.races.is_empty());
        assert!(report.pairs_pruned_common_lock >= 1);
    }

    #[test]
    fn syncp_zero_fp_when_synchronized_by_flag_through_lock() {
        // T1: w(x); acq(L); w(flag); rel(L)
        // T2: acq(L); r(flag); rel(L); r(x)
        let events = vec![
            mk_event(0, "t1", EventKind::MemWrite, "write", "x", "A.java:10"),
            mk_event(1, "t1", EventKind::SyncAcquire, "lock", "L", "A.java:11"),
            mk_event(2, "t1", EventKind::MemWrite, "write", "flag", "A.java:12"),
            mk_event(3, "t1", EventKind::SyncRelease, "unlock", "L", "A.java:13"),
            mk_event(4, "t2", EventKind::SyncAcquire, "lock", "L", "A.java:20"),
            mk_event(5, "t2", EventKind::MemRead, "read", "flag", "A.java:21"),
            mk_event(6, "t2", EventKind::SyncRelease, "unlock", "L", "A.java:22"),
            mk_event(7, "t2", EventKind::MemRead, "read", "x", "A.java:23"),
        ];

        let report = detect_syncp_races(&events);
        assert!(
            report.races.is_empty(),
            "expected 0 races due to rf closure on flag, got {:?}",
            report.races
        );
        assert!(report.pairs_pruned_common_lock >= 1);
        assert!(report.pairs_pruned_causal >= 1);
    }

    #[test]
    fn syncp_zero_fp_with_thread_spawn_and_join() {
        let events = vec![
            mk_event(0, "main", EventKind::MemWrite, "write", "x", "Main.java:10"),
            mk_event(1, "main", EventKind::ThreadCreate, "spawn", "child", "Main.java:11"),
            mk_event(2, "child", EventKind::ThreadStart, "start", "child", "Child.java:1"),
            mk_event(3, "child", EventKind::MemRead, "read", "x", "Child.java:2"),
            mk_event(4, "child", EventKind::MemWrite, "write", "y", "Child.java:3"),
            mk_event(5, "child", EventKind::ThreadEnd, "end", "child", "Child.java:4"),
            mk_event(6, "main", EventKind::SyncAcquire, "thread.join", "join:child", "Main.java:12"),
            mk_event(7, "main", EventKind::MemRead, "read", "y", "Main.java:13"),
        ];

        let report = detect_syncp_races(&events);
        assert!(report.races.is_empty(), "got unexpected races: {:?}", report.races);
        assert_eq!(report.pairs_pruned_causal, 2);
    }

    #[test]
    fn osr_clean_ownership_transfer_vs_violation() {
        // Clean transfer via spawn + queue handoff -> 0 races
        let clean_events = vec![
            mk_event(0, "t1", EventKind::MemWrite, "write", "buf", "Q.java:10"),
            mk_event(1, "t1", EventKind::SyncRelease, "queue.put", "q1", "Q.java:11"),
            mk_event(2, "t2", EventKind::SyncAcquire, "queue.take", "q1", "Q.java:20"),
            mk_event(3, "t2", EventKind::MemWrite, "write", "buf", "Q.java:21"),
            mk_event(4, "t2", EventKind::ThreadCreate, "spawn", "t3", "Q.java:22"),
            mk_event(5, "t3", EventKind::ThreadStart, "start", "t3", "Q.java:30"),
            mk_event(6, "t3", EventKind::MemRead, "read", "buf", "Q.java:31"),
        ];
        let clean_report = detect_osr_races(&clean_events);
        assert!(
            clean_report.races.is_empty(),
            "expected 0 races on clean ownership transfer, got {:?}",
            clean_report.races
        );
        assert!(clean_report.ownership_transfers >= 2);
        assert_eq!(
            clean_report.final_states.get("buf"),
            Some(&OwnershipStateKind::Exclusive)
        );

        // Un-transferred concurrent write-write and read-write -> detected
        let racy_events = vec![
            mk_event(0, "t1", EventKind::MemWrite, "write", "shared", "R.java:10"),
            mk_event(1, "t2", EventKind::MemWrite, "write", "shared", "R.java:20"),
            mk_event(2, "t3", EventKind::MemRead, "read", "shared", "R.java:30"),
        ];
        let racy_report = detect_osr_races(&racy_events);
        assert_eq!(racy_report.races.len(), 2);
        assert_eq!(racy_report.races[0].kind, OsrRaceKind::OwnershipViolation);
        assert_eq!(
            racy_report.races[0].prior_state,
            OwnershipStateKind::Exclusive
        );
        assert_eq!(racy_report.races[1].kind, OsrRaceKind::SharedReadWrite);
        assert_eq!(
            racy_report.races[1].prior_state,
            OwnershipStateKind::SharedMutable
        );
        assert_eq!(
            racy_report.final_states.get("shared"),
            Some(&OwnershipStateKind::SharedMutable)
        );
    }

    #[test]
    fn aerodrome_detects_rwr_rww_and_multivar_cycle_with_zero_fp_when_serialized() {
        // 1. R-W-R inside a lock transaction
        let rwr_events = vec![
            mk_event(0, "t1", EventKind::SyncAcquire, "atomic_begin", "tx1", "A.java:1"),
            mk_event(1, "t1", EventKind::MemRead, "read", "x", "A.java:2"),
            mk_event(2, "t2", EventKind::MemWrite, "write", "x", "A.java:10"),
            mk_event(3, "t1", EventKind::MemRead, "read", "x", "A.java:3"),
            mk_event(4, "t1", EventKind::SyncRelease, "atomic_end", "tx1", "A.java:4"),
        ];
        let rwr = detect_atomicity_violations(&rwr_events);
        assert_eq!(rwr.transactions_analyzed, 1);
        assert!(rwr
            .violations
            .iter()
            .any(|v| v.pattern == AtomicityPattern::ReadWriteRead && v.res == "x"));

        // 2. R-W-W (lost update)
        let rww_events = vec![
            mk_event(0, "t1", EventKind::Step, "tx_begin", "", "B.java:1"),
            mk_event(1, "t1", EventKind::MemRead, "read", "bal", "B.java:2"),
            mk_event(2, "t2", EventKind::MemWrite, "write", "bal", "B.java:10"),
            mk_event(3, "t1", EventKind::MemWrite, "write", "bal", "B.java:3"),
            mk_event(4, "t1", EventKind::Step, "tx_end", "", "B.java:4"),
        ];
        let rww = detect_atomicity_violations(&rww_events);
        assert!(rww
            .violations
            .iter()
            .any(|v| v.pattern == AtomicityPattern::ReadWriteWrite && v.res == "bal"));

        // 3. 2-variable non-serializable cycle: T1: r(x) .. r(y) interleaved with T2: w(x); w(y)
        let cycle_events = vec![
            mk_event(0, "t1", EventKind::SyncAcquire, "lock", "L1", "C.java:1"),
            mk_event(1, "t1", EventKind::MemRead, "read", "x", "C.java:2"),
            mk_event(2, "t2", EventKind::MemWrite, "write", "x", "C.java:10"),
            mk_event(3, "t2", EventKind::MemWrite, "write", "y", "C.java:11"),
            mk_event(4, "t1", EventKind::MemRead, "read", "y", "C.java:3"),
            mk_event(5, "t1", EventKind::SyncRelease, "unlock", "L1", "C.java:4"),
        ];
        let cyc = detect_atomicity_violations(&cycle_events);
        assert!(
            cyc.violations.iter().any(|v| {
                v.pattern == AtomicityPattern::MultiVarCycle
                    && v.res == "x"
                    && v.secondary_res.as_deref() == Some("y")
                    && v.atomic_tid == "t1"
                    && v.interleaving_tid == "t2"
            }),
            "expected MultiVarCycle, got {:?}",
            cyc.violations
        );

        // 4. Clean serialized critical sections -> 0 violations
        let clean_events = vec![
            mk_event(0, "t1", EventKind::SyncAcquire, "lock", "L", "D.java:1"),
            mk_event(1, "t1", EventKind::MemRead, "read", "x", "D.java:2"),
            mk_event(2, "t1", EventKind::MemRead, "read", "y", "D.java:3"),
            mk_event(3, "t1", EventKind::SyncRelease, "unlock", "L", "D.java:4"),
            mk_event(4, "t2", EventKind::SyncAcquire, "lock", "L", "D.java:10"),
            mk_event(5, "t2", EventKind::MemWrite, "write", "x", "D.java:11"),
            mk_event(6, "t2", EventKind::MemWrite, "write", "y", "D.java:12"),
            mk_event(7, "t2", EventKind::SyncRelease, "unlock", "L", "D.java:13"),
        ];
        let clean = detect_atomicity_violations(&clean_events);
        assert!(
            clean.violations.is_empty(),
            "expected 0 violations when serialized, got {:?}",
            clean.violations
        );
        assert_eq!(clean.transactions_analyzed, 2);
    }

    #[test]
    fn pos_scheduler_deterministic_and_uniform_across_conflict_classes() {
        // 1. Determinism for identical seeds
        let trace = vec![
            mk_event(0, "t1", EventKind::Step, "local", "", "P.java:1"),
            mk_event(1, "t1", EventKind::MemWrite, "write", "x", "P.java:2"),
            mk_event(2, "t2", EventKind::MemRead, "read", "x", "P.java:10"),
        ];
        let a1 = PosScheduler::assign_priorities_for_trace(12345, &trace);
        let a2 = PosScheduler::assign_priorities_for_trace(12345, &trace);
        assert_eq!(a1, a2);
        assert_eq!(a1.len(), 3);

        // 2. Priority preservation across local steps and re-roll on racing conflicts
        let mut sched = PosScheduler::new(99);
        let t1_local = PosRunnable {
            tid: "t1".to_string(),
            next_res: None,
            is_write: false,
            is_sync: false,
        };
        let t2_write_x = PosRunnable {
            tid: "t2".to_string(),
            next_res: Some("x".to_string()),
            is_write: true,
            is_sync: false,
        };
        let t1_read_x = PosRunnable {
            tid: "t1".to_string(),
            next_res: Some("x".to_string()),
            is_write: false,
            is_sync: false,
        };
        let _ = sched.choose(&[t1_local.clone(), t2_write_x.clone()]);
        let p1_init = sched.priority_of("t1").unwrap();
        let p2_init = sched.priority_of("t2").unwrap();

        sched.on_executed(&t1_local, &[t2_write_x.clone()]);
        assert_eq!(sched.priority_of("t1"), Some(p1_init));
        assert_eq!(sched.priority_of("t2"), Some(p2_init));

        sched.on_executed(&t2_write_x, &[t1_read_x]);
        assert_ne!(sched.priority_of("t2"), Some(p2_init));
        assert_ne!(sched.priority_of("t1"), Some(p1_init));

        // 3. ~50/50 balance across many seeds even when T1 has 20 local steps before the race
        let mut t1_first = 0usize;
        let mut t2_first = 0usize;
        let num_seeds = 400u64;

        for seed in 0..num_seeds {
            let mut s = PosScheduler::new(seed);
            let mut t1_pc = 0usize;
            let mut t2_done = false;
            let mut t1_hit_x_first = None;

            loop {
                let t1_state = if t1_pc < 20 {
                    Some(PosRunnable {
                        tid: "t1".to_string(),
                        next_res: None,
                        is_write: false,
                        is_sync: false,
                    })
                } else if t1_pc == 20 {
                    Some(PosRunnable {
                        tid: "t1".to_string(),
                        next_res: Some("x".to_string()),
                        is_write: true,
                        is_sync: false,
                    })
                } else {
                    None
                };

                let t2_state = if !t2_done {
                    Some(PosRunnable {
                        tid: "t2".to_string(),
                        next_res: Some("x".to_string()),
                        is_write: true,
                        is_sync: false,
                    })
                } else {
                    None
                };

                let mut runnable = Vec::new();
                if let Some(ref r) = t1_state {
                    runnable.push(r.clone());
                }
                if let Some(ref r) = t2_state {
                    runnable.push(r.clone());
                }
                let Some(chosen) = s.choose(&runnable) else {
                    break;
                };

                if chosen == "t1" {
                    let exec = t1_state.unwrap();
                    let others: Vec<_> = t2_state.into_iter().collect();
                    if t1_pc == 20 && t1_hit_x_first.is_none() {
                        t1_hit_x_first = Some(true);
                    }
                    t1_pc += 1;
                    s.on_executed(&exec, &others);
                } else {
                    let exec = t2_state.unwrap();
                    let others: Vec<_> = t1_state.into_iter().collect();
                    if t1_hit_x_first.is_none() {
                        t1_hit_x_first = Some(false);
                    }
                    t2_done = true;
                    s.on_executed(&exec, &others);
                }
            }

            if t1_hit_x_first == Some(true) {
                t1_first += 1;
            } else {
                t2_first += 1;
            }
        }

        assert!(
            t1_first >= 150 && t2_first >= 150,
            "expected ~50/50 POS balance despite 20 local steps, got t1_first={t1_first}, t2_first={t2_first}"
        );
    }
}
