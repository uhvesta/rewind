//! Bounded-preemption exhaustive schedule exploration via BFS trace-forking.

use crate::prng::derive_seed;
use crate::runner::{execute_single_run, RunMode, RunRequest, WorkerAdapter};
use crate::schedule::{DecisionKind, Schedule};
use crate::schema::{
    classify_outcome, CanonicalEvent, EventKind, OutcomeBreakdown, OutcomeClass, RunRecord,
    StrategyKind,
};
use crate::store::RunStore;
use anyhow::Result;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;

const PROBE_STRATEGIES: &[StrategyKind] = &[
    StrategyKind::Starve,
    StrategyKind::Wakeup,
    StrategyKind::Conflict,
    StrategyKind::Pct,
];

/// Consecutive scheduler steps after which the runtime triggers a fairness demotion (F-SYNC-57),
/// rather than a search-injected preemption.
const SCHEDULER_FAIRNESS_QUOTA: usize = 64;

/// Configuration for bounded-preemption exhaustive schedule search.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExhaustiveConfig {
    pub max_preemptions: u32,
    pub max_runs: usize,
    pub keep_passing: usize,
    pub jobs: Option<usize>,
    pub branch_probe_seeds: u64,
}

impl Default for ExhaustiveConfig {
    fn default() -> Self {
        Self {
            max_preemptions: 2,
            max_runs: 256,
            keep_passing: 1,
            jobs: None,
            branch_probe_seeds: 4,
        }
    }
}

/// Summary of an exhaustive bounded-preemption search.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExhaustiveReport {
    pub max_preemptions: u32,
    /// Effective run budget (`--seeds`, 256 when omitted) the exploration was allowed.
    #[serde(default)]
    pub max_runs: usize,
    pub explored: usize,
    pub pruned_equivalent: usize,
    #[serde(default)]
    pub pruned_equivalent_schedules: usize,
    pub pruned_preemption_bound: usize,
    pub exhaustive_proven: bool,
    pub budget_exhausted: bool,
    pub passed: usize,
    pub failed: usize,
    #[serde(default)]
    pub outcome_breakdown: OutcomeBreakdown,
    pub records: Vec<RunRecord>,
    pub retained_passing: Vec<RunRecord>,
    pub failed_runs: Vec<RunRecord>,
    /// Why coverage could not be certified: one `"<runId>: <why>"` per expanded run whose
    /// decision manifest was missing, truncated, inconsistent or out of schedule bounds.
    #[serde(default)]
    pub coverage_gaps: Vec<String>,
}

impl ExhaustiveReport {
    /// Return the first coverage gap describing why the search was inconclusive, if any.
    pub fn inconclusive_reason(&self) -> Option<&str> {
        self.coverage_gaps
            .iter()
            .find(|gap| gap.contains("inconclusive:"))
            .map(String::as_str)
    }
}

fn is_exec_event(ev: &CanonicalEvent) -> bool {
    !ev.tid.is_empty() && !matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd)
}

fn is_non_preemptive_switch_source(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::ThreadEnd | EventKind::SyncBlock | EventKind::Sleep | EventKind::Timeout
    )
}

fn combine_preemption_steps(trace_steps: &[u64], injected_steps: &[u64]) -> u32 {
    let mut injected_unique: BTreeSet<u64> = injected_steps.iter().copied().collect();
    let mut total = injected_unique.len() as u32;
    for &step in trace_steps {
        if !injected_unique.remove(&step) {
            total = total.saturating_add(1);
        }
    }
    total
}

/// Count total preemptions in a trace, combining search-injected preemption steps with
/// any unforced preemptive thread switches observed in `events` (or `schedule` fallback)
/// without double-counting an injected switch that also appears in the trace.
pub fn count_total_preemptions_with_injected(
    events: &[CanonicalEvent],
    schedule: Option<&Schedule>,
    injected_steps: &[u64],
) -> u32 {
    let exec_events: Vec<&CanonicalEvent> = events.iter().filter(|ev| is_exec_event(ev)).collect();

    if exec_events.len() >= 2 {
        let mut trace_steps = Vec::new();
        let mut consecutive_same_tid = 1usize;
        for w in exec_events.windows(2) {
            let prev = w[0];
            let curr = w[1];
            if prev.tid == curr.tid {
                consecutive_same_tid += 1;
            } else {
                if consecutive_same_tid < SCHEDULER_FAIRNESS_QUOTA
                    && !is_non_preemptive_switch_source(prev.kind)
                {
                    trace_steps.push(curr.step);
                }
                consecutive_same_tid = 1;
            }
        }
        return combine_preemption_steps(&trace_steps, injected_steps);
    }

    if let Some(sched) = schedule {
        if sched.steps.len() >= 2 {
            let mut sched_steps = Vec::new();
            let mut consecutive_same_tid = 1usize;
            for (idx, w) in sched.steps.windows(2).enumerate() {
                if w[0].thread_id == w[1].thread_id {
                    consecutive_same_tid += 1;
                } else {
                    if consecutive_same_tid < SCHEDULER_FAIRNESS_QUOTA
                        && w[0].kind != DecisionKind::ThreadExit
                    {
                        sched_steps.push((idx + 2) as u64);
                    }
                    consecutive_same_tid = 1;
                }
            }
            return combine_preemption_steps(&sched_steps, injected_steps);
        }
    }

    injected_steps
        .iter()
        .copied()
        .collect::<BTreeSet<u64>>()
        .len() as u32
}

/// Count non-exit/non-blocking context switches across threads.
///
/// Inspects consecutive thread-execution `events` (ignoring `RunStart`, `RunEnd`, and
/// empty-`tid` meta events) and counts transitions where `tid` changes and the previous
/// event is not `ThreadEnd`, `SyncBlock`, `Sleep`, `Timeout`, or a fairness-quota demotion
/// (`>= SCHEDULER_FAIRNESS_QUOTA` consecutive steps by the same thread). Falls back to
/// `schedule` steps when fewer than two thread-execution events are available.
pub fn count_preemptions(events: &[CanonicalEvent], schedule: Option<&Schedule>) -> u32 {
    count_total_preemptions_with_injected(events, schedule, &[])
}

fn preemptive_switch_steps_up_to(events: &[CanonicalEvent], max_step: u64) -> Vec<u64> {
    let mut filtered: Vec<&CanonicalEvent> = events
        .iter()
        .filter(|ev| ev.step <= max_step && is_exec_event(ev))
        .collect();
    if !filtered.windows(2).all(|w| w[0].step <= w[1].step) {
        filtered.sort_by_key(|ev| ev.step);
    }
    let mut prev: Option<&CanonicalEvent> = None;
    let mut consecutive_same_tid = 0usize;
    let mut steps = Vec::new();
    for ev in filtered {
        match prev {
            None => {
                prev = Some(ev);
                consecutive_same_tid = 1;
            }
            Some(p) => {
                if p.tid == ev.tid {
                    consecutive_same_tid += 1;
                } else {
                    if consecutive_same_tid < SCHEDULER_FAIRNESS_QUOTA
                        && !is_non_preemptive_switch_source(p.kind)
                    {
                        steps.push(ev.step);
                    }
                    consecutive_same_tid = 1;
                }
                prev = Some(ev);
            }
        }
    }
    steps
}

fn count_preemptions_up_to(events: &[CanonicalEvent], max_step: u64) -> u32 {
    preemptive_switch_steps_up_to(events, max_step).len() as u32
}

fn hash_canonical_event(hasher: &mut Sha256, ev: &CanonicalEvent) {
    hasher.update(ev.step.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(ev.tid.as_bytes());
    hasher.update(b"\0");
    hasher.update(ev.kind.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(ev.op.as_bytes());
    hasher.update(b"\0");
    hasher.update(ev.loc.as_bytes());
    hasher.update(b"\0");
    hasher.update(ev.res.as_bytes());
    hasher.update(b"\0");
    hasher.update(ev.detail.as_bytes());
    hasher.update(ev.t.to_le_bytes());
    hasher.update(b"\n");
}

fn prefix_hash(events: &[CanonicalEvent], max_step: u64) -> String {
    let mut hasher = Sha256::new();
    for ev in events.iter().filter(|ev| ev.step >= 1 && ev.step <= max_step) {
        hash_canonical_event(&mut hasher, ev);
    }
    hex::encode(hasher.finalize())
}

fn next_tid_after_str(events: &[CanonicalEvent], fork_step: u64) -> &str {
    events
        .iter()
        .find(|ev| ev.step > fork_step && is_exec_event(ev))
        .map(|ev| ev.tid.as_str())
        .unwrap_or("")
}

fn next_tid_after(events: &[CanonicalEvent], fork_step: u64) -> String {
    next_tid_after_str(events, fork_step).to_string()
}

/// Identify candidate concurrent decision steps (`step >= 1`) where `>= 2` threads are active
/// or adjacent thread switches / sync / memory events occur.
fn candidate_decision_steps(events: &[CanonicalEvent]) -> Vec<u64> {
    let mut active: BTreeSet<&str> = BTreeSet::new();
    let mut seen_tids: BTreeSet<&str> = BTreeSet::new();
    let mut prev_tid: Option<&str> = None;
    let mut steps = BTreeSet::new();

    for ev in events {
        if matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd) {
            continue;
        }
        if !ev.tid.is_empty() {
            seen_tids.insert(ev.tid.as_str());
            if ev.kind != EventKind::ThreadEnd {
                active.insert(ev.tid.as_str());
            }
        }
        if ev.kind == EventKind::ThreadCreate && !ev.res.is_empty() {
            active.insert(ev.res.as_str());
            seen_tids.insert(ev.res.as_str());
        }

        let switched = prev_tid.is_some_and(|p| !ev.tid.is_empty() && p != ev.tid.as_str());
        let is_sync_or_mem = matches!(
            ev.kind,
            EventKind::MemRead
                | EventKind::MemWrite
                | EventKind::SyncTry
                | EventKind::SyncAcquire
                | EventKind::SyncBlock
                | EventKind::SyncRelease
                | EventKind::Sleep
                | EventKind::Timeout
        );

        if ev.step >= 1
            && (active.len() >= 2 || switched || (seen_tids.len() >= 2 && is_sync_or_mem))
        {
            steps.insert(ev.step);
        }

        if ev.kind == EventKind::ThreadEnd && !ev.tid.is_empty() {
            active.remove(ev.tid.as_str());
        }
        if !ev.tid.is_empty() {
            prev_tid = Some(ev.tid.as_str());
        }
    }

    steps.into_iter().collect()
}

fn is_sync_kind(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::SyncTry
            | EventKind::SyncAcquire
            | EventKind::SyncBlock
            | EventKind::SyncRelease
    )
}

#[cfg(test)]
fn is_step_provably_independent(parent_events: &[CanonicalEvent], step: u64) -> bool {
    let step_events: Vec<&CanonicalEvent> = parent_events
        .iter()
        .filter(|ev| ev.step == step)
        .collect();
    if step_events.is_empty() {
        return false;
    }

    for ev in step_events {
        if !matches!(ev.kind, EventKind::MemRead | EventKind::MemWrite)
            || ev.tid.is_empty()
            || ev.res.is_empty()
        {
            return false;
        }

        let same_thread_writes_res = ev.kind == EventKind::MemRead
            && parent_events.iter().any(|e| {
                e.tid == ev.tid
                    && e.step > ev.step
                    && e.kind == EventKind::MemWrite
                    && e.res == ev.res
            });

        for other in parent_events {
            if matches!(other.kind, EventKind::RunStart | EventKind::RunEnd) {
                continue;
            }
            if other.tid == ev.tid {
                continue;
            }
            // (a) Never prune if another thread has unknown resource identity.
            if matches!(
                other.kind,
                EventKind::Step | EventKind::ExternalIo | EventKind::Unmanaged
            ) || ((matches!(other.kind, EventKind::MemRead | EventKind::MemWrite)
                || is_sync_kind(other.kind))
                && other.res.is_empty())
            {
                return false;
            }
            // Never prune if another thread submits a pool task / spawns a thread after `ev.step`.
            if other.kind == EventKind::ThreadCreate && other.step > ev.step {
                return false;
            }
            // (b) Never prune if another thread has a conflicting access on `ev.res`.
            if other.res == ev.res {
                match ev.kind {
                    EventKind::MemWrite => return false,
                    EventKind::MemRead => {
                        if other.kind == EventKind::MemWrite
                            || is_sync_kind(other.kind)
                            || (same_thread_writes_res && other.kind == EventKind::MemRead)
                        {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
        }
    }

    true
}

#[derive(Clone, Copy, Default)]
enum TidPresence<'a> {
    #[default]
    None,
    One(&'a str),
    Multiple,
}

impl<'a> TidPresence<'a> {
    fn record(&mut self, tid: &'a str) {
        match *self {
            Self::None => *self = Self::One(tid),
            Self::One(existing) if existing == tid => {}
            Self::One(_) | Self::Multiple => *self = Self::Multiple,
        }
    }

    fn has_other_tid(&self, tid: &str) -> bool {
        match *self {
            Self::None => false,
            Self::One(existing) => existing != tid,
            Self::Multiple => true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum TidPresenceOwned {
    #[default]
    None,
    One(String),
    Multiple,
}

impl TidPresenceOwned {
    fn record(&mut self, tid: &str) {
        match self {
            Self::None => *self = Self::One(tid.to_string()),
            Self::One(existing) if existing == tid => {}
            Self::One(_) | Self::Multiple => *self = Self::Multiple,
        }
    }

    fn has_other_tid(&self, tid: &str) -> bool {
        match self {
            Self::None => false,
            Self::One(existing) => existing != tid,
            Self::Multiple => true,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct OwnedResAccessSummary {
    any_access: TidPresenceOwned,
    write_or_sync: TidPresenceOwned,
    read: TidPresenceOwned,
}

/// Cross-trace summary of resource accesses observed across all explored schedules.
///
/// Tracks per-resource thread presence (`any_access`, `write_or_sync`, `read`) across
/// every trace observed during BFS exploration so DPOR never prunes a step as
/// thread-local once any explored trace reveals cross-thread sharing on that resource.
#[derive(Clone, Debug, Default)]
struct GlobalSharedMemory {
    res_summary: HashMap<String, OwnedResAccessSummary>,
}

impl GlobalSharedMemory {
    fn record_events(&mut self, events: &[CanonicalEvent]) {
        for ev in events {
            if matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd) || ev.res.is_empty() {
                continue;
            }
            let tid = ev.tid.as_str();
            let summary = self.res_summary.entry(ev.res.clone()).or_default();
            summary.any_access.record(tid);
            if ev.kind == EventKind::MemWrite || is_sync_kind(ev.kind) {
                summary.write_or_sync.record(tid);
            } else if ev.kind == EventKind::MemRead {
                summary.read.record(tid);
            }
        }
    }

    fn summary(&self, res: &str) -> Option<&OwnedResAccessSummary> {
        self.res_summary.get(res)
    }
}

#[derive(Default)]
struct ResAccessSummary<'a> {
    any_access: TidPresence<'a>,
    write_or_sync: TidPresence<'a>,
    read: TidPresence<'a>,
}

struct IndependenceIndex<'a> {
    events_by_step: HashMap<u64, Vec<&'a CanonicalEvent>>,
    unknown_res_tids: TidPresence<'a>,
    max_tc_top1: Option<(u64, &'a str)>,
    max_tc_top2: Option<(u64, &'a str)>,
    max_write_step_by_tid_res: HashMap<(&'a str, &'a str), u64>,
    res_summary: HashMap<&'a str, ResAccessSummary<'a>>,
    global_shared: Option<&'a GlobalSharedMemory>,
    merged_shared: GlobalSharedMemory,
}

impl<'a> IndependenceIndex<'a> {
    #[cfg(test)]
    fn new(parent_events: &'a [CanonicalEvent]) -> Self {
        Self::new_inner(parent_events, None)
    }

    fn new_with_global(
        parent_events: &'a [CanonicalEvent],
        global_shared: &'a GlobalSharedMemory,
    ) -> Self {
        Self::new_inner(parent_events, Some(global_shared))
    }

    fn new_inner(
        parent_events: &'a [CanonicalEvent],
        global_shared: Option<&'a GlobalSharedMemory>,
    ) -> Self {
        let mut events_by_step: HashMap<u64, Vec<&'a CanonicalEvent>> = HashMap::new();
        let mut unknown_res_tids = TidPresence::None;
        let mut max_tc_by_tid: HashMap<&'a str, u64> = HashMap::new();
        let mut max_write_step_by_tid_res: HashMap<(&'a str, &'a str), u64> = HashMap::new();
        let mut res_summary: HashMap<&'a str, ResAccessSummary<'a>> = HashMap::new();

        for ev in parent_events {
            events_by_step.entry(ev.step).or_default().push(ev);

            if matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd) {
                continue;
            }

            let tid = ev.tid.as_str();
            if matches!(
                ev.kind,
                EventKind::Step | EventKind::ExternalIo | EventKind::Unmanaged
            ) || ((matches!(ev.kind, EventKind::MemRead | EventKind::MemWrite)
                || is_sync_kind(ev.kind))
                && ev.res.is_empty())
            {
                unknown_res_tids.record(tid);
            }

            if ev.kind == EventKind::ThreadCreate {
                let entry = max_tc_by_tid.entry(tid).or_insert(ev.step);
                if ev.step > *entry {
                    *entry = ev.step;
                }
            }

            if ev.kind == EventKind::MemWrite {
                let entry = max_write_step_by_tid_res
                    .entry((tid, ev.res.as_str()))
                    .or_insert(ev.step);
                if ev.step > *entry {
                    *entry = ev.step;
                }
            }

            if !ev.res.is_empty() {
                let summary = res_summary.entry(ev.res.as_str()).or_default();
                summary.any_access.record(tid);
                if ev.kind == EventKind::MemWrite || is_sync_kind(ev.kind) {
                    summary.write_or_sync.record(tid);
                } else if ev.kind == EventKind::MemRead {
                    summary.read.record(tid);
                }
            }
        }

        let mut max_tc_top1: Option<(u64, &'a str)> = None;
        let mut max_tc_top2: Option<(u64, &'a str)> = None;
        for (tid, max_step) in max_tc_by_tid {
            let cand = (max_step, tid);
            match max_tc_top1 {
                None => max_tc_top1 = Some(cand),
                Some(t1) if cand.0 > t1.0 => {
                    max_tc_top2 = max_tc_top1;
                    max_tc_top1 = Some(cand);
                }
                _ => match max_tc_top2 {
                    None => max_tc_top2 = Some(cand),
                    Some(t2) if cand.0 > t2.0 => max_tc_top2 = Some(cand),
                    _ => {}
                },
            }
        }

        Self {
            events_by_step,
            unknown_res_tids,
            max_tc_top1,
            max_tc_top2,
            max_write_step_by_tid_res,
            res_summary,
            global_shared,
            merged_shared: GlobalSharedMemory::default(),
        }
    }

    #[cfg(test)]
    fn merge_trace_events(&mut self, events: &[CanonicalEvent]) {
        self.merged_shared.record_events(events);
    }

    fn has_other_thread_create_after(&self, tid: &str, step: u64) -> bool {
        match (self.max_tc_top1, self.max_tc_top2) {
            (Some((s1, t1)), _) if t1 != tid => s1 > step,
            (_, Some((s2, _))) => s2 > step,
            _ => false,
        }
    }

    fn is_step_provably_independent(&self, step: u64) -> bool {
        let Some(step_events) = self.events_by_step.get(&step) else {
            return false;
        };
        if step_events.is_empty() {
            return false;
        }

        for &ev in step_events {
            if !matches!(ev.kind, EventKind::MemRead | EventKind::MemWrite)
                || ev.tid.is_empty()
                || ev.res.is_empty()
            {
                return false;
            }
            if self.unknown_res_tids.has_other_tid(&ev.tid) {
                return false;
            }
            if self.has_other_thread_create_after(&ev.tid, ev.step) {
                return false;
            }
            let same_thread_writes_res = ev.kind == EventKind::MemRead
                && self
                    .max_write_step_by_tid_res
                    .get(&(ev.tid.as_str(), ev.res.as_str()))
                    .is_some_and(|&s| s > ev.step);

            if let Some(summary) = self.res_summary.get(ev.res.as_str()) {
                match ev.kind {
                    EventKind::MemWrite => {
                        if summary.any_access.has_other_tid(&ev.tid) {
                            return false;
                        }
                    }
                    EventKind::MemRead => {
                        if summary.write_or_sync.has_other_tid(&ev.tid)
                            || (same_thread_writes_res && summary.read.has_other_tid(&ev.tid))
                        {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }

            for shared in [self.global_shared, Some(&self.merged_shared)]
                .into_iter()
                .flatten()
            {
                if let Some(summary) = shared.summary(ev.res.as_str()) {
                    match ev.kind {
                        EventKind::MemWrite => {
                            if summary.any_access.has_other_tid(&ev.tid) {
                                return false;
                            }
                        }
                        EventKind::MemRead => {
                            if summary.write_or_sync.has_other_tid(&ev.tid)
                                || (same_thread_writes_res && summary.read.has_other_tid(&ev.tid))
                            {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
            }
        }

        true
    }
}

struct ParentPrefixScanner<'a> {
    events: &'a [CanonicalEvent],
    monotonic: bool,
    hash_idx: usize,
    hasher: Sha256,
    preempt_idx: usize,
    prev_exec: Option<&'a CanonicalEvent>,
    consecutive_same_tid: usize,
    preempt_steps: Vec<u64>,
    next_idx: usize,
    last_pos_idx: usize,
    last_pos_exec: Option<&'a CanonicalEvent>,
}

impl<'a> ParentPrefixScanner<'a> {
    fn new(events: &'a [CanonicalEvent]) -> Self {
        let monotonic = events.windows(2).all(|w| w[0].step <= w[1].step);
        Self {
            events,
            monotonic,
            hash_idx: 0,
            hasher: Sha256::new(),
            preempt_idx: 0,
            prev_exec: None,
            consecutive_same_tid: 0,
            preempt_steps: Vec::new(),
            next_idx: 0,
            last_pos_idx: 0,
            last_pos_exec: None,
        }
    }

    fn prefix_hash(&mut self, fork_step: u64) -> String {
        if !self.monotonic {
            return prefix_hash(self.events, fork_step);
        }
        while self.hash_idx < self.events.len() && self.events[self.hash_idx].step <= fork_step {
            let ev = &self.events[self.hash_idx];
            if ev.step >= 1 {
                hash_canonical_event(&mut self.hasher, ev);
            }
            self.hash_idx += 1;
        }
        hex::encode(self.hasher.clone().finalize())
    }

    fn advance_preemptions_up_to(&mut self, fork_step: u64) {
        while self.preempt_idx < self.events.len()
            && self.events[self.preempt_idx].step <= fork_step
        {
            let ev = &self.events[self.preempt_idx];
            self.preempt_idx += 1;
            if is_exec_event(ev) {
                match self.prev_exec {
                    None => {
                        self.prev_exec = Some(ev);
                        self.consecutive_same_tid = 1;
                    }
                    Some(prev) => {
                        if prev.tid == ev.tid {
                            self.consecutive_same_tid += 1;
                        } else {
                            if self.consecutive_same_tid < SCHEDULER_FAIRNESS_QUOTA
                                && !is_non_preemptive_switch_source(prev.kind)
                            {
                                self.preempt_steps.push(ev.step);
                            }
                            self.consecutive_same_tid = 1;
                        }
                        self.prev_exec = Some(ev);
                    }
                }
            }
        }
    }

    fn count_preemptions_up_to(&mut self, fork_step: u64) -> u32 {
        if !self.monotonic {
            return count_preemptions_up_to(self.events, fork_step);
        }
        self.advance_preemptions_up_to(fork_step);
        self.preempt_steps.len() as u32
    }

    fn count_preemptions_with_injected_up_to(
        &mut self,
        fork_step: u64,
        prefix_injected: &[u64],
    ) -> u32 {
        if !self.monotonic {
            let trace_steps = preemptive_switch_steps_up_to(self.events, fork_step);
            return combine_preemption_steps(&trace_steps, prefix_injected);
        }
        self.advance_preemptions_up_to(fork_step);
        combine_preemption_steps(&self.preempt_steps, prefix_injected)
    }

    fn next_tid_after(&mut self, fork_step: u64) -> &'a str {
        if !self.monotonic {
            return next_tid_after_str(self.events, fork_step);
        }
        while self.next_idx < self.events.len()
            && (self.events[self.next_idx].step <= fork_step
                || !is_exec_event(&self.events[self.next_idx]))
        {
            self.next_idx += 1;
        }
        self.events
            .get(self.next_idx)
            .map(|ev| ev.tid.as_str())
            .unwrap_or("")
    }

    fn is_preemptive_forced_switch(&mut self, fork_step: u64, forced_tid: u32) -> bool {
        if !self.monotonic {
            return is_preemptive_forced_switch(self.events, fork_step, forced_tid);
        }
        while self.last_pos_idx < self.events.len()
            && self.events[self.last_pos_idx].step <= fork_step
        {
            let ev = &self.events[self.last_pos_idx];
            if ev.step > 0 && is_exec_event(ev) {
                self.last_pos_exec = Some(ev);
            }
            self.last_pos_idx += 1;
        }
        self.last_pos_exec.is_some_and(|prev| {
            crate::prove::parse_tid_str(&prev.tid).is_some_and(|id| id != forced_tid)
                && !is_non_preemptive_switch_source(prev.kind)
        })
    }
}

/// Hash the dependence order in expected linear time. A thread's program
/// order, the write generation seen by each access and a global barrier
/// generation uniquely label the events. Independent events can therefore
/// be accumulated in any order without building pairwise edges.
pub fn canonical_trace_digest(events: &[CanonicalEvent]) -> String {
    let mut threads = HashMap::new();
    let mut writes = HashMap::new();
    let mut barrier = 0u64;
    let mut digest = [0u8; 32];
    for ev in events {
        if matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd) {
            continue;
        }
        let seq = threads.entry(&ev.tid).or_insert(0u64);
        *seq += 1;
        let mut h = Sha256::new();
        h.update(seq.to_le_bytes());
        h.update(barrier.to_le_bytes());
        if matches!(ev.kind, EventKind::MemRead | EventKind::MemWrite)
            && !ev.tid.is_empty()
            && !ev.res.is_empty()
        {
            let generation = writes.entry(&ev.res).or_insert(0u64);
            h.update(generation.to_le_bytes());
            if ev.kind == EventKind::MemWrite {
                *generation += 1;
            }
        } else {
            barrier += 1;
        }
        for field in [
            &ev.tid,
            &ev.kind.to_string(),
            &ev.op,
            &ev.loc,
            &ev.res,
            &ev.detail,
        ] {
            h.update((field.len() as u64).to_le_bytes());
            h.update(field.as_bytes());
        }
        for (byte, hash) in digest.iter_mut().zip(h.finalize()) {
            *byte ^= hash;
        }
    }
    hex::encode(Sha256::digest(digest))
}

/// Record `key` with remaining preemption budget `rem`.
///
/// Returns `true` if `key` is unseen or arrived with strictly higher remaining budget
/// (`rem > visited_max_rem`), updating the stored maximum and allowing exploration.
/// Returns `false` if a previous arrival already explored `key` with `visited_max_rem >= rem`.
fn record_if_higher_budget<K: Ord>(map: &mut BTreeMap<K, u32>, key: K, rem: u32) -> bool {
    match map.get_mut(&key) {
        Some(visited_max_rem) if *visited_max_rem >= rem => false,
        Some(visited_max_rem) => {
            *visited_max_rem = rem;
            true
        }
        None => {
            map.insert(key, rem);
            true
        }
    }
}

/// Record an observed remaining preemption budget `rem` for `key` without ever decreasing
/// an already-recorded `visited_max_rem`.
fn record_observed_budget<K: Ord>(map: &mut BTreeMap<K, u32>, key: K, rem: u32) {
    map.entry(key)
        .and_modify(|visited_max_rem| *visited_max_rem = (*visited_max_rem).max(rem))
        .or_insert(rem);
}

struct ProbeTask {
    fork_step: u64,
    prefix_digest: String,
    child_injected_steps: Vec<u64>,
    recorded_probe: bool,
    req: RunRequest,
}

fn is_preemptive_forced_switch(
    parent_events: &[CanonicalEvent],
    fork_step: u64,
    forced_tid: u32,
) -> bool {
    parent_events
        .iter()
        .rev()
        .find(|e| e.step > 0 && e.step <= fork_step && is_exec_event(e))
        .is_some_and(|prev| {
            crate::prove::parse_tid_str(&prev.tid).is_some_and(|id| id != forced_tid)
                && !is_non_preemptive_switch_source(prev.kind)
        })
}

fn load_run_artifacts(
    store: &RunStore,
    run_id: &str,
) -> (Option<PathBuf>, Vec<CanonicalEvent>, Option<Schedule>) {
    let Ok((_, run_dir)) = store.resolve_run(run_id) else {
        return (None, Vec::new(), None);
    };
    let events = store
        .read_run_events(&run_dir)
        .map(|(evs, _)| evs)
        .unwrap_or_default();
    let sched = Schedule::read_from_file(&run_dir.join("schedule.bin")).ok();
    (Some(run_dir), events, sched)
}

fn execute_probe_batch(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    tasks: Vec<ProbeTask>,
    jobs: Option<usize>,
) -> Result<Vec<(u64, String, Vec<u64>, bool, RunRecord)>> {
    let run_one = |task: ProbeTask| -> Result<(u64, String, Vec<u64>, bool, RunRecord)> {
        let rec = execute_single_run(store, adapter, &task.req)?;
        Ok((
            task.fork_step,
            task.prefix_digest,
            task.child_injected_steps,
            task.recorded_probe,
            rec,
        ))
    };

    match jobs {
        Some(n) if n > 1 => {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(n).build()?;
            pool.install(|| tasks.into_par_iter().map(run_one).collect::<Result<Vec<_>>>())
        }
        _ => tasks.into_iter().map(run_one).collect::<Result<Vec<_>>>(),
    }
}

/// Execute bounded-preemption exhaustive schedule exploration over `template_req`.
pub fn execute_exhaustive_check(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    cfg: &ExhaustiveConfig,
) -> Result<ExhaustiveReport> {
    if cfg.max_runs == 0 {
        return Ok(ExhaustiveReport {
            max_preemptions: cfg.max_preemptions,
            max_runs: cfg.max_runs,
            explored: 0,
            pruned_equivalent: 0,
            pruned_equivalent_schedules: 0,
            pruned_preemption_bound: 0,
            exhaustive_proven: false,
            budget_exhausted: true,
            passed: 0,
            failed: 0,
            outcome_breakdown: OutcomeBreakdown::default(),
            records: Vec::new(),
            retained_passing: Vec::new(),
            failed_runs: Vec::new(),
            coverage_gaps: vec!["inconclusive: max_runs is 0; no schedules explored".to_string()],
        });
    }

    let mut root_req = template_req.clone();
    root_req.strategy = StrategyKind::Pct;
    root_req.depth = cfg.max_preemptions;
    root_req.record_branch_points = true;
    root_req.pass_fast = false;
    root_req.no_cache = true;

    let root_rec = execute_single_run(store, adapter, &root_req)?;
    let (root_dir_opt, root_events, root_sched) = load_run_artifacts(store, &root_rec.run_id);

    let mut explored = 1usize;
    let mut pruned_equivalent = 0usize;
    let mut pruned_equivalent_schedules = 0usize;
    let mut pruned_preemption_bound = 0usize;
    let mut budget_exhausted = false;

    let mut global_shared = GlobalSharedMemory::default();
    global_shared.record_events(&root_events);

    let root_used_preemptions =
        count_total_preemptions_with_injected(&root_events, root_sched.as_ref(), &[]);
    let root_rem = cfg.max_preemptions.saturating_sub(root_used_preemptions);

    let mut records = vec![root_rec.clone()];
    let mut visited_event_hashes: BTreeMap<String, u32> = BTreeMap::new();
    visited_event_hashes.insert(root_rec.event_hash.clone(), root_rem);
    let mut visited_canonical_traces: BTreeMap<String, u32> = BTreeMap::new();
    if !root_events.is_empty() {
        visited_canonical_traces.insert(canonical_trace_digest(&root_events), root_rem);
    }
    let mut visited_branch_keys: BTreeMap<(String, u64, String), u32> = BTreeMap::new();
    let mut probed_prefix_forks: BTreeMap<(String, u64), u32> = BTreeMap::new();
    let mut uncovered = BTreeSet::new();
    let mut complete = !root_events.is_empty() && root_dir_opt.is_some();
    let mut coverage_gaps: Vec<String> = Vec::new();

    let mut bfs_queue: VecDeque<(RunRecord, PathBuf, Vec<CanonicalEvent>, Vec<u64>)> =
        VecDeque::new();
    let root_outcome = classify_outcome(&root_rec);
    if root_events.is_empty() || root_dir_opt.is_none() {
        complete = false;
        coverage_gaps.push(format!(
            "{}: inconclusive: root schedule produced no trace events and could not be expanded",
            root_rec.run_id
        ));
    } else if matches!(
        root_outcome,
        OutcomeClass::HarnessError
            | OutcomeClass::EnvironmentFailure
            | OutcomeClass::TargetNotReached
            | OutcomeClass::InstrumentationAbort
            | OutcomeClass::StepBudgetExhausted
    ) {
        complete = false;
        coverage_gaps.push(format!(
            "{}: inconclusive: root schedule ended with {} and could not be expanded",
            root_rec.run_id, root_outcome
        ));
    } else if let Some(root_dir) = root_dir_opt {
        bfs_queue.push_back((root_rec, root_dir, root_events, Vec::new()));
    }

    let probes_per_step = cfg.branch_probe_seeds.max(1);
    let mut root_expanded = false;

    'bfs: while let Some((parent_rec, parent_dir, parent_events, parent_injected_steps)) =
        bfs_queue.pop_front()
    {
        root_expanded = true;
        let bp_path = parent_dir.join("branch_points.json");
        // Only a present, complete manifest within the schedule's length certifies that every
        // decision of this run is enumerated (workers keep only the newest 5,000 points).
        let manifest = if bp_path.is_file() {
            crate::prove::read_branch_points_manifest(&bp_path)
                .map_err(|err| format!("unreadable decision manifest: {err:#}"))
        } else {
            Err("no decision manifest (branch_points.json missing); trace-inferred decisions cannot certify coverage".to_string())
        };
        let gap = match &manifest {
            Ok(m) => m.completeness().err().or_else(|| {
                let len = Schedule::read_from_file(&parent_dir.join("schedule.bin")).ok()?.steps.len() as u64;
                m.points.iter().find(|p| p.step > len).map(|p| {
                    format!("decision manifest lists step {} beyond schedule length {len}", p.step)
                })
            }),
            Err(why) => Some(why.clone()),
        };
        if let Some(why) = gap {
            complete = false;
            coverage_gaps.push(format!("{}: {why}", parent_rec.run_id));
        }
        let recorded = manifest.is_ok();
        let points = match manifest {
            Ok(m) => m.points,
            Err(_) => crate::prove::derive_branch_points_from_trace(None, &parent_events),
        };
        let remaining_budget = cfg.max_runs.saturating_sub(explored);
        let mut pending_tasks = Vec::new();
        let mut choices = BTreeMap::<u64, BTreeSet<u32>>::new();
        for point in points {
            choices
                .entry(point.step)
                .or_default()
                .extend(point.alternatives);
        }
        if !recorded {
            // Older workers expose only a trace. Keep probing possible hidden
            // decisions, but sampling cannot certify complete coverage.
            for step in candidate_decision_steps(&parent_events) {
                choices.entry(step).or_default();
            }
            if !choices.is_empty() {
                complete = false;
            }
        }
        let mut scanner = ParentPrefixScanner::new(&parent_events);
        let independence = if !recorded {
            Some(IndependenceIndex::new_with_global(
                &parent_events,
                &global_shared,
            ))
        } else {
            None
        };
        'choices: for (step, alternatives) in choices {
            let fork_step = step.saturating_sub(1);
            let prefix_digest = scanner.prefix_hash(fork_step);
            let prefix_injected: Vec<u64> = if recorded {
                parent_injected_steps
                    .iter()
                    .copied()
                    .filter(|&s| s <= fork_step)
                    .collect()
            } else {
                Vec::new()
            };
            let preemptions = if recorded {
                scanner.count_preemptions_with_injected_up_to(fork_step, &prefix_injected)
            } else {
                scanner.count_preemptions_up_to(fork_step)
            };
            if preemptions > cfg.max_preemptions {
                pruned_preemption_bound += 1;
                continue;
            }
            if independence
                .as_ref()
                .is_some_and(|idx| idx.is_step_provably_independent(step))
            {
                pruned_equivalent += 1;
                pruned_equivalent_schedules += 1;
                continue;
            }

            let parent_next_raw = scanner.next_tid_after(fork_step);
            let parent_next_tid = crate::prove::parse_tid_str(parent_next_raw);
            let parent_next = parent_next_tid
                .map(|tid| format!("T{tid}"))
                .unwrap_or_else(|| parent_next_raw.to_string());
            let parent_next_preemptive = parent_next_tid
                .is_some_and(|tid| scanner.is_preemptive_forced_switch(fork_step, tid));
            let parent_next_rem = cfg
                .max_preemptions
                .saturating_sub(preemptions.saturating_add(u32::from(parent_next_preemptive)));
            let key = |tid| (prefix_digest.clone(), fork_step, tid);
            record_observed_budget(&mut visited_branch_keys, key(parent_next), parent_next_rem);
            let alternatives_unknown = alternatives.is_empty();
            let mut probes: Vec<(Option<u32>, Vec<u64>)> = Vec::new();
            for tid in alternatives {
                let is_preemptive = scanner.is_preemptive_forced_switch(fork_step, tid);
                let next_preemptions = preemptions.saturating_add(u32::from(is_preemptive));
                let child_injected = if recorded {
                    // A switch away from a still-runnable thread consumes one
                    // preemption. Blocked or finished threads yield for free.
                    if next_preemptions > cfg.max_preemptions {
                        pruned_preemption_bound += 1;
                        continue;
                    }
                    let mut next_injected = prefix_injected.clone();
                    if is_preemptive {
                        next_injected.push(step);
                    }
                    next_injected
                } else {
                    Vec::new()
                };
                let branch_rem = cfg.max_preemptions.saturating_sub(next_preemptions);
                let branch = key(format!("T{tid}"));
                if !record_if_higher_budget(&mut visited_branch_keys, branch.clone(), branch_rem) {
                    pruned_equivalent += 1;
                    continue;
                }
                uncovered.insert(branch);
                probes.push((Some(tid), child_injected));
            }
            if !recorded && (alternatives_unknown || !probes.is_empty()) {
                let prefix_rem = cfg.max_preemptions.saturating_sub(preemptions);
                if !record_if_higher_budget(
                    &mut probed_prefix_forks,
                    (prefix_digest.clone(), fork_step),
                    prefix_rem,
                ) {
                    pruned_equivalent += 1;
                    continue;
                }
                probes.resize(probes.len().max(probes_per_step as usize), (None, Vec::new()));
            }
            for (probe_idx, (forced_tid, child_injected_steps)) in probes.into_iter().enumerate() {
                // Stop building requests (and hashing further prefixes) once the run budget
                // is spent; the unbuilt probe means coverage is not exhaustive.
                if pending_tasks.len() >= remaining_budget {
                    budget_exhausted = true;
                    break 'choices;
                }
                let strategy = PROBE_STRATEGIES[probe_idx % PROBE_STRATEGIES.len()];
                let seed = derive_seed(template_req.seed, fork_step, probe_idx);
                let mut req = template_req.clone();
                req.mode = RunMode::Fork {
                    parent_run_id: parent_rec.run_id.clone(),
                    parent_dir: parent_dir.clone(),
                    from_step: fork_step,
                };
                req.record_branch_points = true;
                req.forced_step = forced_tid.map(|_| step);
                req.forced_tid = forced_tid;
                req.strategy = strategy;
                req.seed = seed;
                req.depth = cfg.max_preemptions;
                req.pass_fast = false;
                req.no_cache = true;

                pending_tasks.push(ProbeTask {
                    fork_step,
                    prefix_digest: prefix_digest.clone(),
                    child_injected_steps,
                    recorded_probe: recorded,
                    req,
                });
            }
        }
        drop(independence);

        if pending_tasks.is_empty() {
            if budget_exhausted {
                break 'bfs;
            }
            continue;
        }

        let results = execute_probe_batch(store, adapter, pending_tasks, cfg.jobs)?;
        explored += results.len();

        for (fork_step, prefix_digest, child_injected_steps, recorded_probe, child_rec) in results
        {
            let (child_dir_opt, child_events, child_sched) =
                load_run_artifacts(store, &child_rec.run_id);
            global_shared.record_events(&child_events);

            let child_used_preemptions = count_total_preemptions_with_injected(
                &child_events,
                child_sched.as_ref(),
                &child_injected_steps,
            );
            let child_rem = cfg.max_preemptions.saturating_sub(child_used_preemptions);

            let chosen_next_tid = next_tid_after(&child_events, fork_step);
            if child_events.is_empty() || child_dir_opt.is_none() {
                complete = false;
            }
            let chosen_next_tid = crate::prove::parse_tid_str(&chosen_next_tid)
                .map(|tid| format!("T{tid}"))
                .unwrap_or(chosen_next_tid);
            let branch = (prefix_digest, fork_step, chosen_next_tid);
            record_observed_budget(&mut visited_branch_keys, branch.clone(), child_rem);

            records.push(child_rec.clone());

            if !recorded_probe && child_used_preemptions > cfg.max_preemptions {
                pruned_preemption_bound += 1;
                continue;
            }

            uncovered.remove(&branch);
            if !record_if_higher_budget(
                &mut visited_event_hashes,
                child_rec.event_hash.clone(),
                child_rem,
            ) {
                pruned_equivalent += 1;
                continue;
            }
            if !child_events.is_empty()
                && !record_if_higher_budget(
                    &mut visited_canonical_traces,
                    canonical_trace_digest(&child_events),
                    child_rem,
                )
            {
                // Equivalent interleavings can have different remaining budgets.
                // Still account for recorded choices on this distinct prefix.
                if !child_dir_opt
                    .as_ref()
                    .is_some_and(|d| d.join("branch_points.json").is_file())
                {
                    pruned_equivalent += 1;
                    pruned_equivalent_schedules += 1;
                    continue;
                }
            }

            let child_outcome = classify_outcome(&child_rec);
            if !matches!(
                child_outcome,
                OutcomeClass::HarnessError
                    | OutcomeClass::EnvironmentFailure
                    | OutcomeClass::TargetNotReached
            ) {
                if let Some(child_dir) = child_dir_opt {
                    bfs_queue.push_back((child_rec, child_dir, child_events, child_injected_steps));
                }
            }
        }

        if budget_exhausted {
            break 'bfs;
        }
    }

    if !root_expanded && coverage_gaps.iter().all(|g| !g.contains("inconclusive:")) {
        complete = false;
        coverage_gaps.push("inconclusive: root schedule could not be expanded".to_string());
    }

    let mut outcome_breakdown = OutcomeBreakdown::default();
    let mut retained_passing = Vec::new();
    let mut failed_runs = Vec::new();

    for rec in &records {
        let outcome = classify_outcome(rec);
        outcome_breakdown.add_outcome(outcome);
        match outcome {
            OutcomeClass::TargetPass => {
                // A pass only covers its schedule if it is valid evidence (replayable, no
                // unmanaged threads, no blocker); otherwise the certificate has a hole.
                if let Err(why) = crate::evidence::evidence_eligibility(
                    rec,
                    crate::evidence::EvidenceRole::PassingTwin,
                ) {
                    coverage_gaps.push(format!(
                        "{}: passing run is not evidence-eligible ({why})",
                        rec.run_id
                    ));
                }
                if retained_passing.len() < cfg.keep_passing {
                    retained_passing.push(rec.clone());
                } else {
                    let _ = store.delete_run(&rec.run_id);
                }
            }
            OutcomeClass::TargetFailure => {
                failed_runs.push(rec.clone());
            }
            OutcomeClass::HarnessError
            | OutcomeClass::EnvironmentFailure
            | OutcomeClass::InstrumentationAbort
            | OutcomeClass::TargetNotReached
            | OutcomeClass::StepBudgetExhausted => {}
        }
    }

    let passed = outcome_breakdown.target_pass;
    let failed = outcome_breakdown.target_failure;
    let exhaustive_proven = complete
        && coverage_gaps.is_empty()
        && uncovered.is_empty()
        && bfs_queue.is_empty()
        && !budget_exhausted
        && outcome_breakdown.target_failure == 0
        && outcome_breakdown.invalid_runs() == 0
        && outcome_breakdown.target_pass > 0;

    Ok(ExhaustiveReport {
        max_preemptions: cfg.max_preemptions,
        max_runs: cfg.max_runs,
        explored,
        pruned_equivalent,
        pruned_equivalent_schedules,
        pruned_preemption_bound,
        exhaustive_proven,
        budget_exhausted,
        passed,
        failed,
        outcome_breakdown,
        records,
        retained_passing,
        failed_runs,
        coverage_gaps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::WorkerCommand;
    use crate::schema::{
        PerturbationConfig, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
    };
    use std::path::Path;
    use tempfile::tempdir;

    fn make_ev(step: u64, tid: &str, kind: EventKind, loc: &str, res: &str) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t: step * 10,
            tid: tid.to_string(),
            kind,
            op: "op".to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: String::new(),
        }
    }

    fn base_req(seed: u64) -> RunRequest {
        RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "AppTest#testConcurrent".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed,
            depth: 2,
            max_steps: 200,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:1234".to_string(),
            runtime_version: "21".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "junit".to_string(),
            preempt_on: "sync".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        }
    }

    /// Mock adapter whose trace depends on `depth` (max_preemptions) and `(forkFromStep, strategy)`.
    ///
    /// - `bug_at_preemption`:
    ///   - `None`: all schedules pass; at most 2 distinct traces exist -> proves clean & prunes equivalents.
    ///   - `Some(1)`: passes when `depth == 0` (0 preemptions), fails on a 1-preemption fork when `depth >= 1`.
    ///   - `Some(2)`: passes when `depth <= 1`, fails only after a 2-preemption sequence when `depth >= 2`.
    struct ExhaustiveMockAdapter {
        bug_at_preemption: Option<u32>,
    }

    impl WorkerAdapter for ExhaustiveMockAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            if self.bug_at_preemption.is_none() {
                assert_eq!(_req.depth, 1);
                assert!(_req.record_branch_points);
                let points = if matches!(_req.mode, RunMode::Fork { .. }) {
                    assert_eq!((_req.forced_step, _req.forced_tid), (Some(2), Some(1)));
                    r#"{"schemaVersion":"rewind-branch-points/v1","totalBranchPoints":1,"truncated":false,"branchPoints":[{"step":2,"chosenTid":1,"alternatives":[0]}]}"#
                } else {
                    r#"{"schemaVersion":"rewind-branch-points/v1","totalBranchPoints":1,"truncated":false,"branchPoints":[{"step":2,"chosenTid":0,"alternatives":[1,1]}]}"#
                };
                std::fs::write(_run_dir.join("branch_points.json"), points)?;
            }
            let bug_k = self.bug_at_preemption.unwrap_or(999);
            let script = format!(
                r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
depth=$(sed -n 's/.*"depth": *\([0-9]*\).*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")
strategy=$(sed -n 's/.*"strategy": *"\([^"]*\)".*/\1/p' "$cfg")
parent_events=$(sed -n 's/.*"parentEventsPath": *"\([^"]*\)".*/\1/p' "$cfg")

if [ "$mode" = "run" ] || [ -z "$fork_step" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:10","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:11","res":"x","detail":""}}
{{"step":3,"t":30,"tid":"T0","kind":"THREAD_END","op":"end","loc":"App.java:12","res":"","detail":""}}
{{"step":4,"t":40,"tid":"T1","kind":"THREAD_START","op":"start","loc":"App.java:20","res":"","detail":""}}
{{"step":5,"t":50,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"App.java:21","res":"x","detail":""}}
{{"step":6,"t":60,"tid":"T1","kind":"THREAD_END","op":"end","loc":"App.java:22","res":"","detail":""}}
{{"step":7,"t":70,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":70,"failure":null}}
EOF
  exit 0
fi

# Fork mode: check if parent already had a preemption (tag "p1")
parent_had_p1=0
if [ -n "$parent_events" ] && grep -q '"detail":"p1"' "$parent_events"; then
  parent_had_p1=1
fi

if [ "$depth" -eq 0 ]; then
  # 0 preemptions allowed: always stay on T0 -> T1 non-preemptive order (equivalent to root)
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:10","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:11","res":"x","detail":""}}
{{"step":3,"t":30,"tid":"T0","kind":"THREAD_END","op":"end","loc":"App.java:12","res":"","detail":""}}
{{"step":4,"t":40,"tid":"T1","kind":"THREAD_START","op":"start","loc":"App.java:20","res":"","detail":""}}
{{"step":5,"t":50,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"App.java:21","res":"x","detail":""}}
{{"step":6,"t":60,"tid":"T1","kind":"THREAD_END","op":"end","loc":"App.java:22","res":"","detail":""}}
{{"step":7,"t":70,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":70,"failure":null}}
EOF
  exit 0
fi

if [ "$parent_had_p1" = "1" ] && [ "$depth" -ge 2 ] && [ "$fork_step" = "3" ] && [ "$strategy" = "conflict" ]; then
  # 2-preemption interleaving: T0 -> T1 -> T0 -> T1
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:10","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T1","kind":"THREAD_START","op":"start","loc":"App.java:20","res":"","detail":"p1"}}
{{"step":3,"t":30,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"App.java:21","res":"x","detail":""}}
{{"step":4,"t":40,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:11","res":"x","detail":"p2"}}
{{"step":5,"t":50,"tid":"T1","kind":"THREAD_END","op":"end","loc":"App.java:22","res":"","detail":""}}
{{"step":6,"t":60,"tid":"T0","kind":"THREAD_END","op":"end","loc":"App.java:12","res":"","detail":""}}
{{"step":7,"t":70,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}}
EOF
  if [ "{bug_k}" = "2" ]; then
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":7,"virtualTimeNs":70,"failure":{{"kind":"assertion","message":"2-preemption bug","step":4,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 1
  fi
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":70,"failure":null}}
EOF
  exit 0
fi

if [ "$fork_step" = "1" ] && [ "$strategy" = "starve" ]; then
  # 1-preemption interleaving: T0 spawns T1, T1 runs and ends, T0 resumes
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:10","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T1","kind":"THREAD_START","op":"start","loc":"App.java:20","res":"","detail":"p1"}}
{{"step":3,"t":30,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"App.java:21","res":"x","detail":""}}
{{"step":4,"t":40,"tid":"T1","kind":"THREAD_END","op":"end","loc":"App.java:22","res":"","detail":""}}
{{"step":5,"t":50,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:11","res":"x","detail":""}}
{{"step":6,"t":60,"tid":"T0","kind":"THREAD_END","op":"end","loc":"App.java:12","res":"","detail":""}}
{{"step":7,"t":70,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}}
EOF
  if [ "{bug_k}" = "1" ]; then
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":7,"virtualTimeNs":70,"failure":{{"kind":"assertion","message":"1-preemption bug","step":5,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 1
  fi
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":70,"failure":null}}
EOF
  exit 0
fi

# Default: preserve parent prefix if parent had p1, else root trace
if [ "$parent_had_p1" = "1" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:10","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T1","kind":"THREAD_START","op":"start","loc":"App.java:20","res":"","detail":"p1"}}
{{"step":3,"t":30,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"App.java:21","res":"x","detail":""}}
{{"step":4,"t":40,"tid":"T1","kind":"THREAD_END","op":"end","loc":"App.java:22","res":"","detail":""}}
{{"step":5,"t":50,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:11","res":"x","detail":""}}
{{"step":6,"t":60,"tid":"T0","kind":"THREAD_END","op":"end","loc":"App.java:12","res":"","detail":""}}
{{"step":7,"t":70,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}}
EOF
else
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"App.java:10","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"App.java:11","res":"x","detail":""}}
{{"step":3,"t":30,"tid":"T0","kind":"THREAD_END","op":"end","loc":"App.java:12","res":"","detail":""}}
{{"step":4,"t":40,"tid":"T1","kind":"THREAD_START","op":"start","loc":"App.java:20","res":"","detail":""}}
{{"step":5,"t":50,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"App.java:21","res":"x","detail":""}}
{{"step":6,"t":60,"tid":"T1","kind":"THREAD_END","op":"end","loc":"App.java:22","res":"","detail":""}}
{{"step":7,"t":70,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}}
EOF
fi
cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":70,"failure":null}}
EOF
exit 0
"#
            );

            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn count_preemptions_ignores_non_preemptive_switches_and_falls_back_to_schedule() {
        let non_preemptive = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::Step, "a:1", ""),
            make_ev(2, "T0", EventKind::SyncBlock, "a:2", "L1"),
            make_ev(3, "T1", EventKind::Step, "b:1", ""),
            make_ev(4, "T1", EventKind::Sleep, "b:2", ""),
            make_ev(5, "T0", EventKind::Step, "a:3", ""),
            make_ev(6, "T0", EventKind::ThreadEnd, "a:4", ""),
            make_ev(7, "T1", EventKind::Step, "b:3", ""),
            make_ev(8, "T0", EventKind::RunEnd, "", ""),
        ];
        assert_eq!(count_preemptions(&non_preemptive, None), 0);

        let preemptive = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::MemWrite, "a:1", "x"),
            make_ev(2, "T1", EventKind::MemRead, "b:1", "x"),
            make_ev(3, "T0", EventKind::MemWrite, "a:2", "x"),
        ];
        assert_eq!(count_preemptions(&preemptive, None), 2);

        let sched = Schedule::new(
            0,
            vec![
                crate::schedule::ScheduleStep {
                    thread_id: 0,
                    kind: DecisionKind::Run,
                    clock_advance_ns: None,
                },
                crate::schedule::ScheduleStep {
                    thread_id: 1,
                    kind: DecisionKind::Run,
                    clock_advance_ns: None,
                },
                crate::schedule::ScheduleStep {
                    thread_id: 1,
                    kind: DecisionKind::ThreadExit,
                    clock_advance_ns: None,
                },
                crate::schedule::ScheduleStep {
                    thread_id: 0,
                    kind: DecisionKind::Run,
                    clock_advance_ns: None,
                },
            ],
        );
        assert_eq!(count_preemptions(&[], Some(&sched)), 1);
    }

    #[test]
    fn exhaustive_proves_recorded_choices_once_and_prunes_equivalents() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = ExhaustiveMockAdapter {
            bug_at_preemption: None,
        };
        let cfg = ExhaustiveConfig {
            max_preemptions: 1,
            max_runs: 100,
            keep_passing: 1,
            jobs: Some(1),
            branch_probe_seeds: 4,
        };

        let report = execute_exhaustive_check(&store, &adapter, &base_req(0), &cfg).unwrap();
        assert!(report.exhaustive_proven);
        assert_eq!(report.explored, 2);
        assert!(!report.budget_exhausted);
        assert_eq!(report.failed, 0);
        assert!(report.passed > 1);
        assert!(report.pruned_equivalent > 0);
        assert_eq!(report.retained_passing.len(), 1);
        assert_eq!(store.list_runs(None, None, 100).unwrap().len(), 1);
    }

    #[test]
    fn exhaustive_misses_bug_at_k0_and_catches_at_k1_and_k2() {
        // Bug requires 1 preemption: missed at K=0, caught at K=1.
        let dir0 = tempdir().unwrap();
        let store0 = RunStore::new(dir0.path().join("runs"));
        let adapter1 = ExhaustiveMockAdapter {
            bug_at_preemption: Some(1),
        };
        let rep0 = execute_exhaustive_check(
            &store0,
            &adapter1,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 0,
                max_runs: 64,
                keep_passing: 0,
                jobs: Some(1),
                branch_probe_seeds: 4,
            },
        )
        .unwrap();
        assert_eq!(rep0.failed, 0);
        assert!(
            !rep0.exhaustive_proven,
            "trace-only probes lack recorded coverage"
        );

        let dir1 = tempdir().unwrap();
        let store1 = RunStore::new(dir1.path().join("runs"));
        let rep1 = execute_exhaustive_check(
            &store1,
            &adapter1,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 1,
                max_runs: 64,
                keep_passing: 0,
                jobs: Some(1),
                branch_probe_seeds: 4,
            },
        )
        .unwrap();
        assert_eq!(rep1.failed, 1);
        assert!(!rep1.exhaustive_proven);
        assert_eq!(rep1.failed_runs.len(), 1);
        assert_eq!(store1.list_runs(None, None, 100).unwrap().len(), 1);

        // Bug requires 2 preemptions: missed at K=1, caught at K=2.
        let adapter2 = ExhaustiveMockAdapter {
            bug_at_preemption: Some(2),
        };
        let dir_k1 = tempdir().unwrap();
        let store_k1 = RunStore::new(dir_k1.path().join("runs"));
        let rep_k1 = execute_exhaustive_check(
            &store_k1,
            &adapter2,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 1,
                max_runs: 64,
                keep_passing: 0,
                jobs: Some(1),
                branch_probe_seeds: 4,
            },
        )
        .unwrap();
        assert_eq!(rep_k1.failed, 0);

        let dir_k2 = tempdir().unwrap();
        let store_k2 = RunStore::new(dir_k2.path().join("runs"));
        let rep_k2 = execute_exhaustive_check(
            &store_k2,
            &adapter2,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 2,
                max_runs: 128,
                keep_passing: 0,
                jobs: Some(2),
                branch_probe_seeds: 4,
            },
        )
        .unwrap();
        assert!(
            rep_k2.failed >= 1,
            "expected failure at K=2, got rep_k2: explored={}, passed={}, failed={}, pruned_eq={}, pruned_bound={}, budget_exhausted={}",
            rep_k2.explored,
            rep_k2.passed,
            rep_k2.failed,
            rep_k2.pruned_equivalent,
            rep_k2.pruned_preemption_bound,
            rep_k2.budget_exhausted
        );
        assert!(!rep_k2.exhaustive_proven);
    }

    #[test]
    fn exhaustive_respects_budget_exhaustion_and_preemption_bound_pruning() {
        struct OverPreemptAdapter;
        impl WorkerAdapter for OverPreemptAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
if [ "$mode" = "run" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"A.java:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"A.java:2","res":"x","detail":""}
{"step":3,"t":30,"tid":"T1","kind":"MEM_READ","op":"read","loc":"A.java:3","res":"x","detail":""}
{"step":4,"t":40,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}
EOF
else
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"A.java:1","res":"x","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"MEM_READ","op":"read","loc":"A.java:3","res":"x","detail":""}
{"step":3,"t":30,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"A.java:2","res":"x","detail":""}
{"step":4,"t":40,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}
EOF
fi
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":40,"failure":null}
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
        let rep = execute_exhaustive_check(
            &store,
            &OverPreemptAdapter,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 1,
                max_runs: 3,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 2,
            },
        )
        .unwrap();
        assert_eq!(rep.explored, 3);
        assert!(rep.budget_exhausted);
        assert!(!rep.exhaustive_proven);
        assert!(rep.pruned_preemption_bound >= 1);
    }

    #[test]
    fn exhaustive_classifies_all_six_outcomes_and_skips_non_target_bfs_children() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let call_count = std::sync::Arc::new(AtomicUsize::new(0));

        struct SixOutcomeExhaustiveAdapter {
            calls: std::sync::Arc<AtomicUsize>,
        }

        impl WorkerAdapter for SixOutcomeExhaustiveAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let idx = self.calls.fetch_add(1, Ordering::SeqCst);
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
idx={idx}
cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"idx=$idx"}}
{{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"A.java:1","res":"T1","detail":""}}
{{"step":2,"t":20,"tid":"T1","kind":"MEM_READ","op":"read","loc":"A.java:2","res":"x","detail":""}}
EOF
case "$idx" in
  0)
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":20,"failure":null}}
EOF
    exit 0
    ;;
  1)
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":2,"virtualTimeNs":20,"failure":{{"kind":"assertion","message":"real bug","step":2,"thread":"T1","location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 1
    ;;
  2)
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"unmanaged_error","exitCode":1,"steps":2,"virtualTimeNs":20,"failure":{{"kind":"unmanaged_error","message":"raw thread","step":2,"thread":"T1","location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 1
    ;;
  3)
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":2,"virtualTimeNs":20,"failure":{{"kind":"bind_collision","message":"Address already in use","step":2,"thread":"T1","location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 1
    ;;
  4)
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"harness_error","exitCode":2,"steps":0,"virtualTimeNs":0,"failure":{{"kind":"missing_agent_jar","message":"missing jar","step":null,"thread":null,"location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 2
    ;;
  *)
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":0,"virtualTimeNs":0,"targetReached":false,"failure":{{"kind":"assertion","message":"no tests collected","step":null,"thread":null,"location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 1
    ;;
esac
"#
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = SixOutcomeExhaustiveAdapter {
            calls: call_count.clone(),
        };
        let rep = execute_exhaustive_check(
            &store,
            &adapter,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 2,
                max_runs: 6,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 6,
            },
        )
        .unwrap();

        assert_eq!(rep.explored, 6);
        assert_eq!(rep.passed, 1);
        assert_eq!(rep.failed, 1);
        assert_eq!(rep.failed_runs.len(), 1);
        assert_eq!(rep.retained_passing.len(), 1);
        assert!(!rep.exhaustive_proven);
        assert_eq!(rep.outcome_breakdown.target_pass, 1);
        assert_eq!(rep.outcome_breakdown.target_failure, 1);
        assert_eq!(rep.outcome_breakdown.instrumentation_abort, 1);
        assert_eq!(rep.outcome_breakdown.environment_failure, 1);
        assert_eq!(rep.outcome_breakdown.harness_error, 1);
        assert_eq!(rep.outcome_breakdown.target_not_reached, 1);

        // Verify a HarnessError root does not expand into BFS children.
        struct HarnessRootAdapter;
        impl WorkerAdapter for HarnessRootAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"A.java:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"MEM_READ","op":"read","loc":"A.java:2","res":"x","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"harness_error","exitCode":2,"steps":0,"virtualTimeNs":0,"failure":{"kind":"missing_agent_jar","message":"missing jar","step":null,"thread":null,"location":null,"deadlock":null,"divergence":null}}
EOF
exit 2
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().join("runs"));
        let rep_h = execute_exhaustive_check(
            &store2,
            &HarnessRootAdapter,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 2,
                max_runs: 16,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 2,
            },
        )
        .unwrap();
        assert_eq!(rep_h.explored, 1);
        assert_eq!(rep_h.outcome_breakdown.harness_error, 1);
        assert!(!rep_h.exhaustive_proven);
    }

    #[test]
    fn canonical_trace_digest_commutes_only_provably_independent_mem_events() {
        let trace_a = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T2", EventKind::MemWrite, "A.java:1", "a"),
            make_ev(2, "T0", EventKind::MemWrite, "B.java:1", "a"),
            make_ev(3, "T1", EventKind::MemWrite, "C.java:1", "b"),
            make_ev(4, "T0", EventKind::RunEnd, "", ""),
        ];
        let trace_b = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T1", EventKind::MemWrite, "C.java:1", "b"),
            make_ev(2, "T2", EventKind::MemWrite, "A.java:1", "a"),
            make_ev(3, "T0", EventKind::MemWrite, "B.java:1", "a"),
            make_ev(4, "T0", EventKind::RunEnd, "", ""),
        ];
        assert_eq!(
            canonical_trace_digest(&trace_a),
            canonical_trace_digest(&trace_b),
            "disjoint MemWrite on b should commute past conflicting writes on a"
        );

        // Two MemReads on the same resource commute, while Read vs Write does not.
        let rr_1 = vec![
            make_ev(1, "T0", EventKind::MemRead, "a:1", "x"),
            make_ev(2, "T1", EventKind::MemRead, "b:1", "x"),
        ];
        let rr_2 = vec![
            make_ev(1, "T1", EventKind::MemRead, "b:1", "x"),
            make_ev(2, "T0", EventKind::MemRead, "a:1", "x"),
        ];
        assert_eq!(canonical_trace_digest(&rr_1), canonical_trace_digest(&rr_2));

        let rw_1 = vec![
            make_ev(1, "T0", EventKind::MemWrite, "a:1", "x"),
            make_ev(2, "T1", EventKind::MemRead, "b:1", "x"),
        ];
        let rw_2 = vec![
            make_ev(1, "T1", EventKind::MemRead, "b:1", "x"),
            make_ev(2, "T0", EventKind::MemWrite, "a:1", "x"),
        ];
        assert_ne!(canonical_trace_digest(&rw_1), canonical_trace_digest(&rw_2));

        // Never commute across Step, SyncAcquire, or empty-res MemWrite.
        let step_1 = vec![
            make_ev(1, "T0", EventKind::Step, "a:1", ""),
            make_ev(2, "T1", EventKind::MemWrite, "b:1", "y"),
        ];
        let step_2 = vec![
            make_ev(1, "T1", EventKind::MemWrite, "b:1", "y"),
            make_ev(2, "T0", EventKind::Step, "a:1", ""),
        ];
        assert_ne!(canonical_trace_digest(&step_1), canonical_trace_digest(&step_2));

        let sync_1 = vec![
            make_ev(1, "T0", EventKind::SyncAcquire, "a:1", "L1"),
            make_ev(2, "T1", EventKind::MemWrite, "b:1", "y"),
        ];
        let sync_2 = vec![
            make_ev(1, "T1", EventKind::MemWrite, "b:1", "y"),
            make_ev(2, "T0", EventKind::SyncAcquire, "a:1", "L1"),
        ];
        assert_ne!(canonical_trace_digest(&sync_1), canonical_trace_digest(&sync_2));

        let empty_res_1 = vec![
            make_ev(1, "T0", EventKind::MemWrite, "a:1", ""),
            make_ev(2, "T1", EventKind::MemWrite, "b:1", "y"),
        ];
        let empty_res_2 = vec![
            make_ev(1, "T1", EventKind::MemWrite, "b:1", "y"),
            make_ev(2, "T0", EventKind::MemWrite, "a:1", ""),
        ];
        assert_ne!(
            canonical_trace_digest(&empty_res_1),
            canonical_trace_digest(&empty_res_2)
        );
    }

    #[test]
    fn exhaustive_dpor_prunes_independent_disjoint_writes() {
        // T0 and T1 write disjoint buffers (t0_buf and t1_buf) with multiple steps.
        // Without DPOR, each MemWrite decision step triggers branch probes; with DPOR,
        // independent MemWrite steps are pruned before forking and commuting traces are deduped.
        struct IndependentWorkAdapter;
        impl WorkerAdapter for IndependentWorkAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")
strategy=$(sed -n 's/.*"strategy": *"\([^"]*\)".*/\1/p' "$cfg")
parent_events=$(sed -n 's/.*"parentEventsPath": *"\([^"]*\)".*/\1/p' "$cfg")

parent_t1_first=0
if [ -n "$parent_events" ] && grep -q '"detail":"t1_first"' "$parent_events"; then
  parent_t1_first=1
fi

if [ "$parent_t1_first" = "1" ] || { [ "$mode" = "fork" ] && [ "$fork_step" = "0" ] && [ "$strategy" = "starve" ]; }; then
  # Commuting interleaving: T1 writes t1_buf before T0 writes t0_buf
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"Indep.java:10","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"THREAD_START","op":"start","loc":"Indep.java:20","res":"","detail":"t1_first"}
{"step":3,"t":30,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Indep.java:21","res":"t1_buf","detail":"w1"}
{"step":4,"t":40,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Indep.java:22","res":"t1_buf","detail":"w2"}
{"step":5,"t":50,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Indep.java:23","res":"t1_buf","detail":"w3"}
{"step":6,"t":60,"tid":"T1","kind":"THREAD_END","op":"end","loc":"Indep.java:24","res":"","detail":""}
{"step":7,"t":70,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"Indep.java:11","res":"t0_buf","detail":"w1"}
{"step":8,"t":80,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"Indep.java:12","res":"t0_buf","detail":"w2"}
{"step":9,"t":90,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"Indep.java:13","res":"t0_buf","detail":"w3"}
{"step":10,"t":100,"tid":"T0","kind":"THREAD_END","op":"end","loc":"Indep.java:14","res":"","detail":""}
{"step":11,"t":110,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}
EOF
else
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"Indep.java:10","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"Indep.java:11","res":"t0_buf","detail":"w1"}
{"step":3,"t":30,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"Indep.java:12","res":"t0_buf","detail":"w2"}
{"step":4,"t":40,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"Indep.java:13","res":"t0_buf","detail":"w3"}
{"step":5,"t":50,"tid":"T0","kind":"THREAD_END","op":"end","loc":"Indep.java:14","res":"","detail":""}
{"step":6,"t":60,"tid":"T1","kind":"THREAD_START","op":"start","loc":"Indep.java:20","res":"","detail":""}
{"step":7,"t":70,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Indep.java:21","res":"t1_buf","detail":"w1"}
{"step":8,"t":80,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Indep.java:22","res":"t1_buf","detail":"w2"}
{"step":9,"t":90,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Indep.java:23","res":"t1_buf","detail":"w3"}
{"step":10,"t":100,"tid":"T1","kind":"THREAD_END","op":"end","loc":"Indep.java:24","res":"","detail":""}
{"step":11,"t":110,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}
EOF
fi
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":11,"virtualTimeNs":110,"failure":null}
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
        let rep = execute_exhaustive_check(
            &store,
            &IndependentWorkAdapter,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 1,
                max_runs: 100,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 4,
            },
        )
        .unwrap();

        assert!(
            !rep.exhaustive_proven,
            "expected uncertified trace-only exploration, got rep: explored={}, passed={}, failed={}, pruned_eq={}, pruned_sched={}, pruned_bound={}, budget_exhausted={}, breakdown={:?}",
            rep.explored,
            rep.passed,
            rep.failed,
            rep.pruned_equivalent,
            rep.pruned_equivalent_schedules,
            rep.pruned_preemption_bound,
            rep.budget_exhausted,
            rep.outcome_breakdown
        );
        assert_eq!(rep.failed, 0);
        assert!(
            rep.pruned_equivalent_schedules > 0,
            "expected DPOR to prune independent steps, got {rep:?}"
        );
        // Root has 4 non-independent decision steps (THREAD_CREATE, T0 THREAD_END, T1 THREAD_START, T1 THREAD_END)
        // vs 10 total decision steps without DPOR (1 + 10*4 = 41 runs without pruning).
        // With DPOR, all 6 MEM_WRITE steps are skipped before forking, keeping explored <= 18.
        assert!(
            rep.explored < 25,
            "expected significantly fewer runs with DPOR pruning, got explored={}",
            rep.explored
        );
    }

    #[test]
    fn exhaustive_dpor_does_not_prune_shared_counter_or_unknown_step_and_catches_race() {
        // 1. Shared resource `shared_counter`: race bug occurs only when preempting before MEM_WRITE.
        struct SharedCounterAdapter;
        impl WorkerAdapter for SharedCounterAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")
strategy=$(sed -n 's/.*"strategy": *"\([^"]*\)".*/\1/p' "$cfg")

if [ "$mode" = "fork" ] && [ "$fork_step" = "2" ] && [ "$strategy" = "conflict" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"Counter.java:10","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"MEM_READ","op":"read","loc":"Counter.java:11","res":"shared_counter","detail":""}
{"step":3,"t":30,"tid":"T1","kind":"THREAD_START","op":"start","loc":"Counter.java:20","res":"","detail":""}
{"step":4,"t":40,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Counter.java:21","res":"shared_counter","detail":""}
{"step":5,"t":50,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"Counter.java:12","res":"shared_counter","detail":""}
{"step":6,"t":60,"tid":"T1","kind":"THREAD_END","op":"end","loc":"Counter.java:22","res":"","detail":""}
{"step":7,"t":70,"tid":"T0","kind":"THREAD_END","op":"end","loc":"Counter.java:13","res":"","detail":""}
{"step":8,"t":80,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":8,"virtualTimeNs":80,"failure":{"kind":"assertion","message":"lost update on shared_counter","step":5,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi

cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"Counter.java:10","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"MEM_READ","op":"read","loc":"Counter.java:11","res":"shared_counter","detail":""}
{"step":3,"t":30,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"Counter.java:12","res":"shared_counter","detail":""}
{"step":4,"t":40,"tid":"T0","kind":"THREAD_END","op":"end","loc":"Counter.java:13","res":"","detail":""}
{"step":5,"t":50,"tid":"T1","kind":"THREAD_START","op":"start","loc":"Counter.java:20","res":"","detail":""}
{"step":6,"t":60,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Counter.java:21","res":"shared_counter","detail":""}
{"step":7,"t":70,"tid":"T1","kind":"THREAD_END","op":"end","loc":"Counter.java:22","res":"","detail":""}
{"step":8,"t":80,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":8,"virtualTimeNs":80,"failure":null}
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
        let rep = execute_exhaustive_check(
            &store,
            &SharedCounterAdapter,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 1,
                max_runs: 64,
                keep_passing: 0,
                jobs: Some(1),
                branch_probe_seeds: 4,
            },
        )
        .unwrap();

        assert_eq!(rep.failed, 1);
        assert_eq!(rep.failed_runs.len(), 1);
        assert!(!rep.exhaustive_proven);
        assert_eq!(rep.pruned_equivalent_schedules, 0);

        // 2. Unknown-resource Step event prevents unsound pruning even on disjoint MemWrite.
        let events_with_unknown_step = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::ThreadCreate, "A.java:1", "T1"),
            make_ev(2, "T0", EventKind::MemWrite, "A.java:2", "t0_buf"),
            make_ev(3, "T1", EventKind::Step, "B.java:1", ""),
            make_ev(4, "T0", EventKind::RunEnd, "", ""),
        ];
        assert!(
            !is_step_provably_independent(&events_with_unknown_step, 2),
            "Step on other thread has unknown resource identity and must disable pruning"
        );
        assert!(
            !is_step_provably_independent(&events_with_unknown_step, 3),
            "Step event itself must never be pruned"
        );
    }

    /// Single-thread (T0-only) worker that always passes and writes `branch_points.json` in the
    /// shape selected by `kind`, plus a `schedule.bin` with one record per decision. Listed points
    /// offer T1 at steps >= 2; with `max_preemptions = 0` each is a preemption of the running T0
    /// and is pruned by the bound, so only manifest completeness decides certification.
    struct ManifestMockAdapter {
        kind: &'static str,
    }

    impl WorkerAdapter for ManifestMockAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            run_dir: &Path,
            config_path: &Path,
        ) -> Result<WorkerCommand> {
            let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
kind = "__KIND__"
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
    {"step": 1, "t": 10, "tid": "T0", "kind": "MEM_WRITE", "op": "write", "loc": "Solo.java:1", "res": "x", "detail": ""},
    {"step": 2, "t": 20, "tid": "T0", "kind": "MEM_READ", "op": "read", "loc": "Solo.java:2", "res": "x", "detail": ""},
    {"step": 3, "t": 30, "tid": "T0", "kind": "MEM_WRITE", "op": "write", "loc": "Solo.java:3", "res": "x", "detail": ""},
    {"step": 4, "t": 40, "tid": "T0", "kind": "RUN_END", "op": "end", "loc": "", "res": "", "detail": ""},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
decisions = 5001 if kind == "truncated" else 3
sched = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + (0).to_bytes(8, "little")
sched += bytes([0, 0]) * decisions
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(sched)
def bp(step):
    return {"step": step, "chosenTid": 0, "alternatives": [1], "loc": "Solo.java:2", "op": "read"}
def manifest(steps, total, truncated):
    return {"schemaVersion": "rewind-branch-points/v1", "runId": "mock", "totalBranchPoints": total,
            "truncated": truncated, "branchPoints": [bp(s) for s in steps]}
doc = None
if kind == "truncated":
    # 5,001 decisions; the worker keeps the newest 5,000 and drops decision 1.
    doc = manifest(range(2, 5002), 5001, True)
elif kind == "empty_object":
    doc = {}
elif kind == "inconsistent":
    doc = manifest([2, 3], 3, False)
elif kind == "beyond_schedule":
    doc = manifest([2, 9], 2, False)
elif kind in ("complete", "complete_not_replayable"):
    doc = manifest([2, 3], 2, False)
if doc is not None:
    with open(os.path.join(run_dir, "branch_points.json"), "w") as f:
        json.dump(doc, f)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as f:
    json.dump({"status": "pass", "exitCode": 0, "steps": 4, "virtualTimeNs": 40, "failure": None,
               "replayable": kind != "complete_not_replayable"}, f)
"#
            .replace("__KIND__", self.kind);
            Ok(WorkerCommand {
                program: "python3".to_string(),
                args: vec![
                    "-c".to_string(),
                    script,
                    config_path.to_string_lossy().into_owned(),
                ],
                env: Vec::new(),
                cwd: Some(run_dir.to_path_buf()),
            })
        }
    }

    fn run_manifest_case(kind: &'static str) -> ExhaustiveReport {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        execute_exhaustive_check(
            &store,
            &ManifestMockAdapter { kind },
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 0,
                max_runs: 16,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 2,
            },
        )
        .unwrap()
    }

    fn assert_uncertified(kind: &'static str) -> ExhaustiveReport {
        let rep = run_manifest_case(kind);
        assert_eq!(rep.failed, 0, "{kind}: mock never fails");
        assert!(rep.passed >= 1, "{kind}: root must pass");
        assert!(
            !rep.exhaustive_proven,
            "{kind}: incomplete decision manifest must not certify coverage (explored={}, passed={})",
            rep.explored,
            rep.passed
        );
        assert_eq!(rep.coverage_gaps.len(), 1, "{kind}: one gap for the root: {:?}", rep.coverage_gaps);
        let root_id = &rep.records[0].run_id;
        assert!(
            rep.coverage_gaps[0].starts_with(&format!("{root_id}: ")),
            "{kind}: gap names the run: {:?}",
            rep.coverage_gaps
        );
        rep
    }

    #[test]
    fn exhaustive_truncated_manifest_with_5001_decisions_is_not_proven() {
        let rep = assert_uncertified("truncated");
        assert!(rep.coverage_gaps[0].contains("truncated: 5000 of 5001"), "{:?}", rep.coverage_gaps);
    }

    #[test]
    fn exhaustive_empty_object_manifest_is_not_proven() {
        let rep = assert_uncertified("empty_object");
        assert!(rep.coverage_gaps[0].contains("totalBranchPoints"), "{:?}", rep.coverage_gaps);
    }

    #[test]
    fn exhaustive_missing_manifest_on_single_thread_trace_is_not_proven() {
        let rep = assert_uncertified("missing");
        assert!(rep.coverage_gaps[0].contains("missing"), "{:?}", rep.coverage_gaps);
    }

    #[test]
    fn exhaustive_inconsistent_manifest_count_is_not_proven() {
        let rep = assert_uncertified("inconsistent");
        assert!(
            rep.coverage_gaps[0].contains("totalBranchPoints=3 but 2 listed"),
            "{:?}",
            rep.coverage_gaps
        );
    }

    #[test]
    fn exhaustive_manifest_step_beyond_schedule_is_not_proven() {
        let rep = assert_uncertified("beyond_schedule");
        assert!(
            rep.coverage_gaps[0].contains("step 9 beyond schedule length 3"),
            "{:?}",
            rep.coverage_gaps
        );
    }

    #[test]
    fn exhaustive_complete_manifest_on_tiny_state_space_is_proven() {
        let rep = run_manifest_case("complete");
        assert!(rep.exhaustive_proven, "complete manifest must still certify: {rep:?}");
        assert!(rep.coverage_gaps.is_empty(), "{:?}", rep.coverage_gaps);
    }

    /// Complete manifest and a tiny state space, but the only pass reports `replayable: false`.
    /// Before (predicted from reading the old code, not measured): `exhaustive_proven == true`.
    /// After: not certified, one coverage gap naming the run and `not_replayable`.
    #[test]
    fn exhaustive_ineligible_pass_is_not_proven() {
        let rep = run_manifest_case("complete_not_replayable");
        assert_eq!(rep.failed, 0);
        assert_eq!(rep.passed, 1, "the root pass is still counted as a pass: {rep:?}");
        assert!(!rep.exhaustive_proven, "an ineligible pass must not certify coverage: {rep:?}");
        let root_id = &rep.records[0].run_id;
        assert_eq!(
            rep.coverage_gaps,
            vec![format!("{root_id}: passing run is not evidence-eligible (not_replayable)")]
        );
    }

    #[test]
    fn branch_points_manifest_completeness_rejects_legacy_and_partial_files() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("branch_points.json");
        std::fs::write(&path, r#"[{"step":2,"chosenTid":0,"alternatives":[1]}]"#).unwrap();
        let legacy = crate::prove::read_branch_points_manifest(&path).unwrap();
        assert_eq!((legacy.total_branch_points, legacy.truncated), (None, None));
        assert_eq!(legacy.points.len(), 1);
        assert!(legacy.completeness().is_err());
        assert_eq!(crate::prove::parse_branch_points_file(&path).unwrap().len(), 1);

        std::fs::write(
            &path,
            r#"{"schemaVersion":"rewind-branch-points/v1","totalBranchPoints":1,"truncated":false,"branchPoints":[{"step":2,"chosenTid":0,"alternatives":[1]}]}"#,
        )
        .unwrap();
        let full = crate::prove::read_branch_points_manifest(&path).unwrap();
        assert_eq!(full.completeness(), Ok(()));

        let mut other = full.clone();
        other.schema_version = "rewind-branch-points/v2".to_string();
        assert!(other.completeness().unwrap_err().contains("unsupported"));
        let mut no_flag = full.clone();
        no_flag.truncated = None;
        assert!(no_flag.completeness().unwrap_err().contains("truncated flag"));
    }

    #[test]
    fn exhaustive_does_not_prune_root_with_fairness_switches_and_finds_bug() {
        struct FairnessSwitchAdapter;
        impl WorkerAdapter for FairnessSwitchAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
forced_step = cfg.get("forcedStep")
forced_tid = cfg.get("forcedTid")

def ev(step, tid, kind, loc, res="", detail=""):
    return {"step": step, "t": step * 10, "tid": tid, "kind": kind, "op": "op", "loc": loc, "res": res, "detail": detail}

if mode == "fork" and forced_step == 2 and forced_tid == 1:
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:10", "T1"),
        ev(2, "T1", "MEM_WRITE", "App.java:20", "x", "p1"),
        ev(3, "T0", "MEM_WRITE", "App.java:11", "x"),
        ev(4, "T1", "THREAD_END", "App.java:21"),
        ev(5, "T0", "THREAD_END", "App.java:12"),
        ev(6, "T0", "RUN_END", ""),
    ]
    bp = {"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 1, "truncated": False,
          "branchPoints": [{"step": 2, "chosenTid": 1, "alternatives": [0]}]}
    res = {"status": "fail", "exitCode": 1, "steps": 6, "virtualTimeNs": 60,
           "failure": {"kind": "assertion", "message": "1-preemption bug", "step": 3, "thread": "T0",
                       "location": None, "deadlock": None, "divergence": None}}
    code = 1
else:
    events = [ev(0, "T0", "RUN_START", ""), ev(1, "T0", "THREAD_CREATE", "App.java:10", "T1")]
    step = 2
    for _ in range(64):
        events.append(ev(step, "T0", "MEM_READ", "App.java:11", "x"))
        step += 1
    events.append(ev(step, "T1", "THREAD_START", "App.java:20"))
    step += 1
    for _ in range(64):
        events.append(ev(step, "T1", "MEM_READ", "App.java:21", "x"))
        step += 1
    for _ in range(65):
        events.append(ev(step, "T0", "MEM_READ", "App.java:12", "x"))
        step += 1
    events.append(ev(step, "T1", "MEM_WRITE", "App.java:22", "x"))
    step += 1
    events.append(ev(step, "T1", "THREAD_END", "App.java:23"))
    step += 1
    events.append(ev(step, "T0", "THREAD_END", "App.java:13"))
    step += 1
    events.append(ev(step, "T0", "RUN_END", ""))
    bp = {"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 1, "truncated": False,
          "branchPoints": [{"step": 2, "chosenTid": 0, "alternatives": [1]}]}
    res = {"status": "pass", "exitCode": 0, "steps": step, "virtualTimeNs": step * 10, "failure": None}
    code = 0

with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for e in events:
        out.write(json.dumps(e, separators=(",", ":")) + "\n")
with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
    json.dump(bp, out)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
sys.exit(code)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut req = base_req(0);
        req.max_steps = 500;
        let report = execute_exhaustive_check(
            &store,
            &FairnessSwitchAdapter,
            &req,
            &ExhaustiveConfig {
                max_preemptions: 2,
                max_runs: 16,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 2,
            },
        )
        .unwrap();

        let (_, root_dir) = store.resolve_run(&report.records[0].run_id).unwrap();
        let (root_events, _) = store.read_run_events(&root_dir).unwrap();
        assert_eq!(count_preemptions(&root_events, None), 0);
        assert!(report.explored > 1, "root must not be pruned: {report:?}");
        assert!(report.failed >= 1, "expected 1-preemption bug to be found: {report:?}");
    }

    #[test]
    fn exhaustive_records_inconclusive_reason_when_root_cannot_be_expanded() {
        // 1. max_runs == 0
        let dir0 = tempdir().unwrap();
        let store0 = RunStore::new(dir0.path().join("runs"));
        let rep_zero = execute_exhaustive_check(
            &store0,
            &ExhaustiveMockAdapter {
                bug_at_preemption: None,
            },
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 1,
                max_runs: 0,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 1,
            },
        )
        .unwrap();
        assert!(!rep_zero.exhaustive_proven);
        assert!(rep_zero.inconclusive_reason().is_some());
        assert!(rep_zero
            .coverage_gaps
            .iter()
            .any(|g| g.contains("inconclusive:")));

        // 2. Root with invalid outcome (TargetNotReached) or empty events.
        struct UnexpandableRootAdapter {
            empty_events: bool,
        }
        impl WorkerAdapter for UnexpandableRootAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
empty = __EMPTY__
if empty:
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        pass
    res = {"status": "pass", "exitCode": 0, "steps": 0, "virtualTimeNs": 0, "failure": None}
    code = 0
else:
    with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
        out.write(json.dumps({"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""}) + "\n")
        out.write(json.dumps({"step": 1, "t": 10, "tid": "T0", "kind": "RUN_END", "op": "end", "loc": "", "res": "", "detail": ""}) + "\n")
    res = {"status": "fail", "exitCode": 1, "steps": 0, "virtualTimeNs": 0, "targetReached": False,
           "failure": {"kind": "assertion", "message": "no tests collected", "step": None, "thread": None,
                       "location": None, "deadlock": None, "divergence": None}}
    code = 1
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
sys.exit(code)
"#
                .replace("__EMPTY__", if self.empty_events { "True" } else { "False" });
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script,
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        for empty_events in [false, true] {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let rep = execute_exhaustive_check(
                &store,
                &UnexpandableRootAdapter { empty_events },
                &base_req(0),
                &ExhaustiveConfig {
                    max_preemptions: 2,
                    max_runs: 16,
                    keep_passing: 1,
                    jobs: Some(1),
                    branch_probe_seeds: 2,
                },
            )
            .unwrap();
            assert!(!rep.exhaustive_proven);
            assert!(rep.inconclusive_reason().is_some(), "empty_events={empty_events}: {rep:?}");
            assert!(rep
                .coverage_gaps
                .iter()
                .any(|g| g.contains("inconclusive:")));
        }
    }

    #[test]
    fn exhaustive_dpor_does_not_prune_rmw_read_or_pool_task_submission_and_finds_two_level_bug() {
        // 1a. RMW read pair: T0 MemRead(x) followed by T0 MemWrite(x) when T1 only has MemRead(x).
        let rmw_events = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::ThreadCreate, "App.java:10", "T1"),
            make_ev(2, "T0", EventKind::MemRead, "App.java:11", "x"),
            make_ev(3, "T0", EventKind::MemWrite, "App.java:12", "x"),
            make_ev(4, "T1", EventKind::MemRead, "App.java:20", "x"),
            make_ev(5, "T0", EventKind::RunEnd, "", ""),
        ];
        assert!(
            !is_step_provably_independent(&rmw_events, 2),
            "read half of an RMW pair must not be pruned when another thread reads the same resource"
        );

        // 1b. Pool task submission: T1 MemWrite(buf1) when T0 has a later ThreadCreate at step > 1.
        let pool_events = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T1", EventKind::MemWrite, "App.java:20", "buf1"),
            make_ev(2, "T0", EventKind::ThreadCreate, "App.java:11", "T2"),
            make_ev(3, "T2", EventKind::MemWrite, "App.java:30", "buf2"),
            make_ev(4, "T0", EventKind::RunEnd, "", ""),
        ];
        assert!(
            !is_step_provably_independent(&pool_events, 1),
            "step before another thread's ThreadCreate must not be pruned"
        );

        // 2. End-to-end 2-level recorded exploration with baseline & post-fork switches > max_preemptions.
        struct TwoLevelRecordedBugAdapter;
        impl WorkerAdapter for TwoLevelRecordedBugAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
forced_step = cfg.get("forcedStep")
forced_tid = cfg.get("forcedTid")
parent_events_path = cfg.get("parentEventsPath")

parent_had_p1 = False
if parent_events_path and os.path.isfile(parent_events_path):
    with open(parent_events_path) as pf:
        parent_had_p1 = '"detail":"p1"' in pf.read()

def ev(step, tid, kind, loc, res="", detail=""):
    return {"step": step, "t": step * 10, "tid": tid, "kind": kind, "op": "op", "loc": loc, "res": res, "detail": detail}

if mode == "fork" and parent_had_p1 and forced_step == 5 and forced_tid == 1:
    # Level-2 fork (2 search-injected preemptions; step 2->3 is a non-preemptive SyncBlock yield):
    # triggers torn-read / RMW bug.
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:10", "T1"),
        ev(2, "T1", "SYNC_BLOCK", "App.java:20", "L1", "p1"),
        ev(3, "T0", "MEM_READ", "App.java:11", "y"),
        ev(4, "T0", "MEM_READ", "App.java:12", "x"),
        ev(5, "T1", "MEM_WRITE", "App.java:21", "x", "p2"),
        ev(6, "T0", "MEM_WRITE", "App.java:13", "x"),
        ev(7, "T0", "THREAD_END", "App.java:14"),
        ev(8, "T1", "THREAD_END", "App.java:22"),
        ev(9, "T0", "RUN_END", ""),
    ]
    bp = {"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 2, "truncated": False,
          "branchPoints": [{"step": 2, "chosenTid": 1, "alternatives": [0]},
                           {"step": 5, "chosenTid": 1, "alternatives": [0]}]}
    res = {"status": "fail", "exitCode": 1, "steps": 9, "virtualTimeNs": 90,
           "failure": {"kind": "assertion", "message": "torn-read RMW bug", "step": 6, "thread": "T0",
                       "location": None, "deadlock": None, "divergence": None}}
    code = 1
elif mode == "fork" and forced_step == 2 and forced_tid == 1:
    # Level-1 fork: 1 search-injected preemption (step 2, then non-preemptive SyncBlock yield to T0)
    # plus > 2 total post-fork switches (steps 6 and 7).
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:10", "T1"),
        ev(2, "T1", "SYNC_BLOCK", "App.java:20", "L1", "p1"),
        ev(3, "T0", "MEM_READ", "App.java:11", "y"),
        ev(4, "T0", "MEM_READ", "App.java:12", "x"),
        ev(5, "T0", "MEM_WRITE", "App.java:13", "x"),
        ev(6, "T1", "MEM_WRITE", "App.java:21", "y"),
        ev(7, "T0", "MEM_READ", "App.java:14", "y"),
        ev(8, "T0", "THREAD_END", "App.java:15"),
        ev(9, "T1", "THREAD_END", "App.java:22"),
        ev(10, "T0", "RUN_END", ""),
    ]
    bp = {"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 2, "truncated": False,
          "branchPoints": [{"step": 2, "chosenTid": 1, "alternatives": [0]},
                           {"step": 5, "chosenTid": 0, "alternatives": [1]}]}
    res = {"status": "pass", "exitCode": 0, "steps": 10, "virtualTimeNs": 100, "failure": None}
    code = 0
else:
    # Root: has > 2 baseline switches (4 total switches).
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:10", "T1"),
        ev(2, "T0", "MEM_READ", "App.java:12", "x"),
        ev(3, "T1", "MEM_READ", "App.java:20", "y"),
        ev(4, "T0", "MEM_READ", "App.java:13", "y"),
        ev(5, "T1", "MEM_READ", "App.java:21", "y"),
        ev(6, "T0", "MEM_WRITE", "App.java:14", "x"),
        ev(7, "T0", "THREAD_END", "App.java:15"),
        ev(8, "T1", "THREAD_END", "App.java:22"),
        ev(9, "T0", "RUN_END", ""),
    ]
    bp = {"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 1, "truncated": False,
          "branchPoints": [{"step": 2, "chosenTid": 0, "alternatives": [1]}]}
    res = {"status": "pass", "exitCode": 0, "steps": 9, "virtualTimeNs": 90, "failure": None}
    code = 0

with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for e in events:
        out.write(json.dumps(e, separators=(",", ":")) + "\n")
with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
    json.dump(bp, out)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
sys.exit(code)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let report = execute_exhaustive_check(
            &store,
            &TwoLevelRecordedBugAdapter,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 2,
                max_runs: 32,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 2,
            },
        )
        .unwrap();

        assert!(report.failed >= 1, "expected 2-level bug to be found: {report:?}");
        assert!(report.explored >= 3, "expected root + level-1 + level-2 runs: {report:?}");
    }

    #[test]
    fn parent_prefix_scanner_matches_naive_helpers_across_steps() {
        let mut trace = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::ThreadCreate, "App.java:10", "T1"),
            make_ev(2, "T0", EventKind::MemRead, "App.java:11", "x"),
            make_ev(3, "T1", EventKind::MemWrite, "App.java:20", "x"),
            make_ev(4, "T1", EventKind::SyncBlock, "App.java:21", "L1"),
            make_ev(5, "T0", EventKind::SyncAcquire, "App.java:12", "L1"),
            make_ev(6, "T0", EventKind::Sleep, "App.java:13", ""),
            make_ev(7, "T1", EventKind::MemRead, "App.java:22", "y"),
            make_ev(8, "T1", EventKind::ThreadEnd, "App.java:23", ""),
        ];
        trace[2].detail = "first_read".to_string();

        // Add >= 64 consecutive steps on T0 so fairness-quota demotion triggers cleanly.
        let mut step = 9u64;
        for _ in 0..SCHEDULER_FAIRNESS_QUOTA {
            trace.push(make_ev(step, "T0", EventKind::MemRead, "App.java:14", "z"));
            step += 1;
        }
        trace.push(make_ev(step, "T2", EventKind::MemWrite, "App.java:30", "z"));
        step += 1;
        trace.push(make_ev(step, "T0", EventKind::MemWrite, "App.java:15", "z"));
        step += 1;
        trace.push(make_ev(step, "", EventKind::Step, "meta", ""));
        step += 1;
        trace.push(make_ev(step, "T0", EventKind::RunEnd, "", ""));

        let mut scanner = ParentPrefixScanner::new(&trace);
        assert!(scanner.monotonic);

        // Include repeated fork_step=0 (as occurs for step=0 and step=1 in 'choices).
        let mut fork_steps = vec![0u64, 0u64];
        fork_steps.extend(1..=step + 1);
        for fork_step in fork_steps {
            assert_eq!(
                scanner.prefix_hash(fork_step),
                prefix_hash(&trace, fork_step),
                "prefix_hash mismatch at fork_step={fork_step}"
            );
            assert_eq!(
                scanner.count_preemptions_up_to(fork_step),
                count_preemptions_up_to(&trace, fork_step),
                "count_preemptions_up_to mismatch at fork_step={fork_step}"
            );
            assert_eq!(
                scanner.next_tid_after(fork_step),
                next_tid_after(&trace, fork_step),
                "next_tid_after mismatch at fork_step={fork_step}"
            );
            for forced_tid in 0..=2 {
                assert_eq!(
                    scanner.is_preemptive_forced_switch(fork_step, forced_tid),
                    is_preemptive_forced_switch(&trace, fork_step, forced_tid),
                    "is_preemptive_forced_switch mismatch at fork_step={fork_step}, forced_tid={forced_tid}"
                );
            }
        }

        // Unsorted-step defensive fallback trace.
        let unsorted = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(3, "T1", EventKind::MemWrite, "App.java:20", "x"),
            make_ev(1, "T0", EventKind::MemRead, "App.java:10", "x"),
            make_ev(2, "T0", EventKind::SyncBlock, "App.java:11", "L1"),
            make_ev(4, "T0", EventKind::RunEnd, "", ""),
        ];
        let mut fallback_scanner = ParentPrefixScanner::new(&unsorted);
        assert!(!fallback_scanner.monotonic);
        for fork_step in [0u64, 0, 1, 2, 3, 4, 5] {
            assert_eq!(
                fallback_scanner.prefix_hash(fork_step),
                prefix_hash(&unsorted, fork_step)
            );
            assert_eq!(
                fallback_scanner.count_preemptions_up_to(fork_step),
                count_preemptions_up_to(&unsorted, fork_step)
            );
            assert_eq!(
                fallback_scanner.next_tid_after(fork_step),
                next_tid_after(&unsorted, fork_step)
            );
            for forced_tid in 0..=1 {
                assert_eq!(
                    fallback_scanner.is_preemptive_forced_switch(fork_step, forced_tid),
                    is_preemptive_forced_switch(&unsorted, fork_step, forced_tid)
                );
            }
        }
    }

    #[test]
    fn independence_index_matches_naive_is_step_provably_independent() {
        // 1. Disjoint writes, shared reads, conflicting write/sync, and RMW same-thread write.
        let trace1 = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::MemWrite, "A.java:1", "t0_only"),
            make_ev(2, "T0", EventKind::MemRead, "A.java:2", "shared_ro"),
            make_ev(3, "T1", EventKind::MemRead, "B.java:1", "shared_ro"),
            make_ev(4, "T0", EventKind::MemRead, "A.java:3", "rmw_var"),
            make_ev(5, "T0", EventKind::MemWrite, "A.java:4", "rmw_var"),
            make_ev(6, "T1", EventKind::MemRead, "B.java:2", "rmw_var"),
            make_ev(7, "T0", EventKind::MemRead, "A.java:5", "rmw_var"),
            make_ev(8, "T0", EventKind::MemRead, "A.java:6", "sync_var"),
            make_ev(9, "T1", EventKind::SyncAcquire, "B.java:3", "sync_var"),
            make_ev(10, "T0", EventKind::RunEnd, "", ""),
        ];
        let idx1 = IndependenceIndex::new(&trace1);
        for step in 0..=11 {
            assert_eq!(
                idx1.is_step_provably_independent(step),
                is_step_provably_independent(&trace1, step),
                "trace1 mismatch at step={step}"
            );
        }
        assert!(idx1.is_step_provably_independent(1));
        assert!(idx1.is_step_provably_independent(2));
        assert!(!idx1.is_step_provably_independent(4));
        assert!(!idx1.is_step_provably_independent(5));
        assert!(!idx1.is_step_provably_independent(6));
        assert!(idx1.is_step_provably_independent(7));
        assert!(!idx1.is_step_provably_independent(8));

        // 2. ThreadCreate after step from same vs other thread (with multiple ThreadCreates per tid).
        let trace2 = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::MemWrite, "A.java:1", "buf0"),
            make_ev(2, "T1", EventKind::ThreadCreate, "B.java:1", "T2"),
            make_ev(3, "T0", EventKind::MemWrite, "A.java:2", "buf0"),
            make_ev(4, "T0", EventKind::ThreadCreate, "A.java:3", "T3"),
            make_ev(5, "T0", EventKind::MemWrite, "A.java:4", "buf0"),
            make_ev(6, "T0", EventKind::ThreadCreate, "A.java:5", "T4"),
            make_ev(7, "T0", EventKind::RunEnd, "", ""),
        ];
        let idx2 = IndependenceIndex::new(&trace2);
        for step in 0..=8 {
            assert_eq!(
                idx2.is_step_provably_independent(step),
                is_step_provably_independent(&trace2, step),
                "trace2 mismatch at step={step}"
            );
        }
        assert!(!idx2.is_step_provably_independent(1));
        assert!(idx2.is_step_provably_independent(3));
        assert!(idx2.is_step_provably_independent(5));

        // 3. Unknown resource identity (Step / ExternalIo / Unmanaged / empty-res MemRead & Sync).
        let same_thread_unknown = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::MemWrite, "A.java:1", "buf0"),
            make_ev(2, "T0", EventKind::Step, "A.java:2", ""),
            make_ev(3, "T0", EventKind::ExternalIo, "A.java:3", "net"),
            make_ev(4, "T0", EventKind::Unmanaged, "A.java:4", ""),
            make_ev(5, "T0", EventKind::MemRead, "A.java:5", ""),
            make_ev(6, "T0", EventKind::SyncAcquire, "A.java:6", ""),
            make_ev(7, "T0", EventKind::RunEnd, "", ""),
        ];
        let idx_same = IndependenceIndex::new(&same_thread_unknown);
        for step in 0..=8 {
            assert_eq!(
                idx_same.is_step_provably_independent(step),
                is_step_provably_independent(&same_thread_unknown, step),
                "same_thread_unknown mismatch at step={step}"
            );
        }
        assert!(idx_same.is_step_provably_independent(1));

        for unknown_ev in [
            make_ev(2, "T1", EventKind::Step, "B.java:1", ""),
            make_ev(2, "T1", EventKind::ExternalIo, "B.java:1", "file"),
            make_ev(2, "T1", EventKind::Unmanaged, "B.java:1", ""),
            make_ev(2, "T1", EventKind::MemRead, "B.java:1", ""),
            make_ev(2, "T1", EventKind::SyncRelease, "B.java:1", ""),
        ] {
            let trace = vec![
                make_ev(0, "T0", EventKind::RunStart, "", ""),
                make_ev(1, "T0", EventKind::MemWrite, "A.java:1", "buf0"),
                unknown_ev,
                make_ev(3, "T0", EventKind::RunEnd, "", ""),
            ];
            let idx = IndependenceIndex::new(&trace);
            for step in 0..=4 {
                assert_eq!(
                    idx.is_step_provably_independent(step),
                    is_step_provably_independent(&trace, step),
                    "other_thread_unknown mismatch at step={step}"
                );
            }
            assert!(!idx.is_step_provably_independent(1));
        }
    }

    #[test]
    fn budget_monotone_pruning_preserves_higher_remaining_budget_and_finds_bug() {
        // 1. Direct unit checks on budget-monotone visited_event_hashes and visited_branch_keys.
        let mut visited_hashes: BTreeMap<String, u32> = BTreeMap::new();
        assert!(record_if_higher_budget(&mut visited_hashes, "h1".to_string(), 0));
        assert!(
            !record_if_higher_budget(&mut visited_hashes, "h1".to_string(), 0),
            "equal remaining budget must be pruned"
        );
        assert!(
            record_if_higher_budget(&mut visited_hashes, "h1".to_string(), 1),
            "0-remaining-budget visit must NOT prune a later >=1-remaining-budget arrival"
        );
        assert_eq!(visited_hashes.get("h1"), Some(&1));
        assert!(
            !record_if_higher_budget(&mut visited_hashes, "h1".to_string(), 1),
            "equal remaining budget after upgrade must be pruned"
        );
        assert!(
            !record_if_higher_budget(&mut visited_hashes, "h1".to_string(), 0),
            "lower remaining budget after higher-budget visit must be pruned"
        );
        assert!(record_if_higher_budget(&mut visited_hashes, "h1".to_string(), 2));
        assert_eq!(visited_hashes.get("h1"), Some(&2));

        let mut visited_branches: BTreeMap<(String, u64, String), u32> = BTreeMap::new();
        let bkey = ("p".to_string(), 1u64, "T1".to_string());
        assert!(record_if_higher_budget(&mut visited_branches, bkey.clone(), 0));
        assert!(
            record_if_higher_budget(&mut visited_branches, bkey.clone(), 1),
            "0-budget branch must NOT prune a later 1-budget branch arrival"
        );
        record_observed_budget(&mut visited_branches, bkey.clone(), 0);
        assert_eq!(
            visited_branches.get(&bkey),
            Some(&1),
            "record_observed_budget must never decrease visited_max_rem"
        );
        assert!(!record_if_higher_budget(&mut visited_branches, bkey.clone(), 1));
        assert!(!record_if_higher_budget(&mut visited_branches, bkey, 0));

        // 2. End-to-end: Root visits a Mazurkiewicz equivalence class with 3 preemptions
        //    (rem = 0 at K=2). Fork produces an equivalent interleaving with only 1 preemption
        //    (rem = 1 > 0). Budget-monotone pruning must NOT prune it so its child catches the bug.
        struct BudgetMonotoneAdapter;
        impl WorkerAdapter for BudgetMonotoneAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
fork_step = cfg.get("forkFromStep")
strategy = cfg.get("strategy")
parent_events_path = cfg.get("parentEventsPath")

parent_is_low_preempt = False
if parent_events_path and os.path.isfile(parent_events_path):
    with open(parent_events_path) as pf:
        txt = pf.read()
        parent_is_low_preempt = '"step":3,"t":30,"tid":"T0","kind":"MEM_WRITE","op":"w2"' in txt

def ev(step, tid, kind, op, loc, res=""):
    return {"step": step, "t": step * 10, "tid": tid, "kind": kind, "op": op, "loc": loc, "res": res, "detail": ""}

if mode == "fork" and parent_is_low_preempt and fork_step == 3 and strategy == "starve":
    # 2-preemption failing schedule discovered only if the higher-budget equivalent trace was enqueued.
    events = [
        ev(0, "T0", "RUN_START", "start", ""),
        ev(1, "T0", "THREAD_CREATE", "spawn", "App.java:1", "T1"),
        ev(2, "T0", "MEM_WRITE", "w1", "App.java:10", "a"),
        ev(3, "T0", "MEM_WRITE", "w2", "App.java:11", "a"),
        ev(4, "T1", "MEM_WRITE", "w1", "App.java:20", "b"),
        ev(5, "T1", "MEM_WRITE", "w4", "App.java:21", "x"),
        ev(6, "T0", "MEM_WRITE", "w3", "App.java:12", "x"),
        ev(7, "T0", "RUN_END", "end", ""),
    ]
    res = {"status": "fail", "exitCode": 1, "steps": 7, "virtualTimeNs": 70,
           "failure": {"kind": "assertion", "message": "higher-budget equivalent uncovered bug",
                       "step": 6, "thread": "T0", "location": None, "deadlock": None, "divergence": None}}
    code = 1
elif mode == "fork" and not parent_is_low_preempt and fork_step == 0 and strategy == "starve":
    # Mazurkiewicz-equivalent to root, but uses only 1 preemption (rem = 1 at K=2).
    events = [
        ev(0, "T0", "RUN_START", "start", ""),
        ev(1, "T0", "THREAD_CREATE", "spawn", "App.java:1", "T1"),
        ev(2, "T0", "MEM_WRITE", "w1", "App.java:10", "a"),
        ev(3, "T0", "MEM_WRITE", "w2", "App.java:11", "a"),
        ev(4, "T0", "MEM_WRITE", "w3", "App.java:12", "x"),
        ev(5, "T1", "MEM_WRITE", "w1", "App.java:20", "b"),
        ev(6, "T1", "MEM_WRITE", "w4", "App.java:21", "x"),
        ev(7, "T0", "RUN_END", "end", ""),
    ]
    res = {"status": "pass", "exitCode": 0, "steps": 7, "virtualTimeNs": 70, "failure": None}
    code = 0
else:
    # Root (3 preemptions -> rem = 0 at K=2), Mazurkiewicz-equivalent to the 1-preemption child.
    events = [
        ev(0, "T0", "RUN_START", "start", ""),
        ev(1, "T0", "THREAD_CREATE", "spawn", "App.java:1", "T1"),
        ev(2, "T0", "MEM_WRITE", "w1", "App.java:10", "a"),
        ev(3, "T1", "MEM_WRITE", "w1", "App.java:20", "b"),
        ev(4, "T0", "MEM_WRITE", "w2", "App.java:11", "a"),
        ev(5, "T0", "MEM_WRITE", "w3", "App.java:12", "x"),
        ev(6, "T1", "MEM_WRITE", "w4", "App.java:21", "x"),
        ev(7, "T0", "RUN_END", "end", ""),
    ]
    res = {"status": "pass", "exitCode": 0, "steps": 7, "virtualTimeNs": 70, "failure": None}
    code = 0

with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for e in events:
        out.write(json.dumps(e, separators=(",", ":")) + "\n")
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
sys.exit(code)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let report = execute_exhaustive_check(
            &store,
            &BudgetMonotoneAdapter,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 2,
                max_runs: 32,
                keep_passing: 4,
                jobs: Some(1),
                branch_probe_seeds: 2,
            },
        )
        .unwrap();

        assert!(
            report.failed >= 1,
            "higher-remaining-budget equivalent trace must not be pruned by 0-budget root: {report:?}"
        );
    }

    #[test]
    fn unforced_preemptions_counted_with_branch_points_and_no_double_counting() {
        // 1. Direct unit checks on ParentPrefixScanner & count_total_preemptions_with_injected.
        let trace = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::ThreadCreate, "App.java:1", "T1"),
            make_ev(2, "T1", EventKind::MemRead, "App.java:2", "x"), // injected switch at step 2
            make_ev(3, "T0", EventKind::MemRead, "App.java:3", "y"), // unforced switch at step 3
            make_ev(4, "T0", EventKind::SyncBlock, "App.java:4", "L1"),
            make_ev(5, "T1", EventKind::MemRead, "App.java:5", "z"), // non-preemptive from SyncBlock
            make_ev(6, "T0", EventKind::MemWrite, "App.java:6", "x"), // unforced switch at step 6
            make_ev(7, "T0", EventKind::RunEnd, "", ""),
        ];
        let mut scanner = ParentPrefixScanner::new(&trace);
        assert_eq!(scanner.count_preemptions_with_injected_up_to(1, &[]), 0);
        assert_eq!(
            scanner.count_preemptions_with_injected_up_to(2, &[2]),
            1,
            "injected switch appearing in trace must not be double-counted"
        );
        assert_eq!(
            scanner.count_preemptions_with_injected_up_to(3, &[2]),
            2,
            "unforced trace switch at step 3 must be counted alongside injected step 2"
        );
        assert_eq!(
            scanner.count_preemptions_with_injected_up_to(5, &[2]),
            2,
            "non-preemptive switch from SyncBlock must not be counted"
        );
        assert_eq!(scanner.count_preemptions_with_injected_up_to(6, &[2]), 3);
        assert_eq!(count_total_preemptions_with_injected(&trace, None, &[2]), 3);
        assert_eq!(
            count_total_preemptions_with_injected(&trace, None, &[2, 99]),
            4,
            "injected step absent from trace switches must still be counted"
        );

        // Unsorted-step defensive fallback must match.
        let unsorted = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(3, "T0", EventKind::MemRead, "App.java:3", "y"),
            make_ev(1, "T0", EventKind::ThreadCreate, "App.java:1", "T1"),
            make_ev(2, "T1", EventKind::MemRead, "App.java:2", "x"),
            make_ev(4, "T0", EventKind::RunEnd, "", ""),
        ];
        let mut unsorted_scanner = ParentPrefixScanner::new(&unsorted);
        assert!(!unsorted_scanner.monotonic);
        assert_eq!(
            unsorted_scanner.count_preemptions_with_injected_up_to(3, &[2]),
            2
        );

        // 2. End-to-end with branch_points.json present (recorded == true) and max_preemptions = 1:
        //    Root already has 1 unforced preemption at step 2 (T0 -> T1). Forcing T0 at step 4
        //    would be a 2nd preemption (> max_preemptions = 1) and MUST be pruned.
        struct UnforcedPreemptRecordedAdapter;
        impl WorkerAdapter for UnforcedPreemptRecordedAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]

def ev(step, tid, kind, loc, res=""):
    return {"step": step, "t": step * 10, "tid": tid, "kind": kind, "op": "op", "loc": loc, "res": res, "detail": ""}

if mode == "fork":
    raise SystemExit("fork must not be spawned when unforced prefix preemption already consumed K=1")

events = [
    ev(0, "T0", "RUN_START", ""),
    ev(1, "T0", "THREAD_CREATE", "App.java:1", "T1"),
    ev(2, "T1", "MEM_READ", "App.java:2", "x"),
    ev(3, "T1", "MEM_READ", "App.java:3", "y"),
    ev(4, "T1", "MEM_WRITE", "App.java:4", "x"),
    ev(5, "T1", "THREAD_END", "App.java:5"),
    ev(6, "T0", "THREAD_END", "App.java:6"),
    ev(7, "T0", "RUN_END", ""),
]
bp = {"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 1, "truncated": False,
      "branchPoints": [{"step": 4, "chosenTid": 1, "alternatives": [0]}]}
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for e in events:
        out.write(json.dumps(e, separators=(",", ":")) + "\n")
with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
    json.dump(bp, out)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump({"status": "pass", "exitCode": 0, "steps": 7, "virtualTimeNs": 70, "failure": None}, out)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let dir1 = tempdir().unwrap();
        let store1 = RunStore::new(dir1.path().join("runs"));
        let rep1 = execute_exhaustive_check(
            &store1,
            &UnforcedPreemptRecordedAdapter,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 1,
                max_runs: 16,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 2,
            },
        )
        .unwrap();
        assert_eq!(rep1.explored, 1, "over-budget fork must be pruned: {rep1:?}");
        assert_eq!(rep1.pruned_preemption_bound, 1);
        assert!(rep1.exhaustive_proven, "{rep1:?}");

        // 3. End-to-end no double-counting with branch_points.json present and max_preemptions = 2:
        //    Child 1 has 1 injected preemption at step 2 (also visible as trace switch at step 2),
        //    then yields non-preemptively via SyncBlock, then forks at step 4 (2nd preemption).
        //    If step 2 were double-counted (2 + 1 = 3 > 2), Child 2 would be wrongly pruned.
        struct NoDoubleCountRecordedAdapter;
        impl WorkerAdapter for NoDoubleCountRecordedAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
forced_step = cfg.get("forcedStep")
forced_tid = cfg.get("forcedTid")

def ev(step, tid, kind, loc, res="", detail=""):
    return {"step": step, "t": step * 10, "tid": tid, "kind": kind, "op": "op", "loc": loc, "res": res, "detail": detail}

if mode == "fork" and forced_step == 4 and forced_tid == 1:
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:1", "T1"),
        ev(2, "T1", "SYNC_BLOCK", "App.java:2", "L1", "p1"),
        ev(3, "T0", "MEM_READ", "App.java:3", "x"),
        ev(4, "T1", "MEM_WRITE", "App.java:4", "x", "p2"),
        ev(5, "T1", "THREAD_END", "App.java:5"),
        ev(6, "T0", "THREAD_END", "App.java:6"),
        ev(7, "T0", "RUN_END", ""),
    ]
    bp = {"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 2, "truncated": False,
          "branchPoints": [{"step": 2, "chosenTid": 1, "alternatives": [0]},
                           {"step": 4, "chosenTid": 1, "alternatives": [0]}]}
    res = {"status": "fail", "exitCode": 1, "steps": 7, "virtualTimeNs": 70,
           "failure": {"kind": "assertion", "message": "2-preemption bug", "step": 4, "thread": "T1",
                       "location": None, "deadlock": None, "divergence": None}}
    code = 1
elif mode == "fork" and forced_step == 2 and forced_tid == 1:
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:1", "T1"),
        ev(2, "T1", "SYNC_BLOCK", "App.java:2", "L1", "p1"),
        ev(3, "T0", "MEM_READ", "App.java:3", "x"),
        ev(4, "T0", "MEM_WRITE", "App.java:4", "x"),
        ev(5, "T0", "THREAD_END", "App.java:5"),
        ev(6, "T1", "THREAD_END", "App.java:6"),
        ev(7, "T0", "RUN_END", ""),
    ]
    bp = {"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 2, "truncated": False,
          "branchPoints": [{"step": 2, "chosenTid": 1, "alternatives": [0]},
                           {"step": 4, "chosenTid": 0, "alternatives": [1]}]}
    res = {"status": "pass", "exitCode": 0, "steps": 7, "virtualTimeNs": 70, "failure": None}
    code = 0
else:
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:1", "T1"),
        ev(2, "T0", "MEM_READ", "App.java:3", "x"),
        ev(3, "T0", "THREAD_END", "App.java:5"),
        ev(4, "T1", "THREAD_END", "App.java:6"),
        ev(5, "T0", "RUN_END", ""),
    ]
    bp = {"schemaVersion": "rewind-branch-points/v1", "totalBranchPoints": 1, "truncated": False,
          "branchPoints": [{"step": 2, "chosenTid": 0, "alternatives": [1]}]}
    res = {"status": "pass", "exitCode": 0, "steps": 5, "virtualTimeNs": 50, "failure": None}
    code = 0

with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for e in events:
        out.write(json.dumps(e, separators=(",", ":")) + "\n")
with open(os.path.join(run_dir, "branch_points.json"), "w") as out:
    json.dump(bp, out)
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
sys.exit(code)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().join("runs"));
        let rep2 = execute_exhaustive_check(
            &store2,
            &NoDoubleCountRecordedAdapter,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 2,
                max_runs: 16,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 2,
            },
        )
        .unwrap();
        assert_eq!(rep2.failed, 1, "injected switch must not be double-counted: {rep2:?}");
        assert_eq!(rep2.explored, 3, "{rep2:?}");
    }

    #[test]
    fn independence_index_merges_cross_thread_shared_memory_dynamically() {
        // 1. Direct unit checks: trace 1 looks T0-only on every resource, then trace 2 reveals
        //    cross-thread accesses on dyn_w, dyn_r, dyn_rmw, and dyn_sync_r.
        let trace1 = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::MemWrite, "A.java:1", "dyn_w"),
            make_ev(2, "T0", EventKind::MemRead, "A.java:2", "dyn_r"),
            make_ev(3, "T0", EventKind::MemRead, "A.java:3", "dyn_rmw"),
            make_ev(4, "T0", EventKind::MemWrite, "A.java:4", "dyn_rmw"),
            make_ev(5, "T0", EventKind::MemWrite, "A.java:5", "truly_local"),
            make_ev(6, "T0", EventKind::MemRead, "A.java:6", "ro_shared"),
            make_ev(7, "T0", EventKind::MemRead, "A.java:7", "dyn_sync_r"),
            make_ev(8, "T0", EventKind::RunEnd, "", ""),
        ];
        let mut idx = IndependenceIndex::new(&trace1);
        for step in 1..=7 {
            assert!(
                idx.is_step_provably_independent(step),
                "before merging trace2, step {step} looks T0-only"
            );
        }

        let trace2 = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T1", EventKind::MemRead, "B.java:1", "dyn_w"),
            make_ev(2, "T1", EventKind::MemWrite, "B.java:2", "dyn_r"),
            make_ev(3, "T1", EventKind::MemRead, "B.java:3", "dyn_rmw"),
            make_ev(4, "T1", EventKind::MemRead, "B.java:4", "ro_shared"),
            make_ev(5, "T1", EventKind::MemWrite, "B.java:5", "t1_only"),
            make_ev(6, "T1", EventKind::SyncAcquire, "B.java:6", "dyn_sync_r"),
            make_ev(7, "T0", EventKind::RunEnd, "", ""),
        ];
        idx.merge_trace_events(&trace2);
        assert!(!idx.is_step_provably_independent(1), "T1 read on dyn_w conflicts with T0 write");
        assert!(!idx.is_step_provably_independent(2), "T1 write on dyn_r conflicts with T0 read");
        assert!(
            !idx.is_step_provably_independent(3),
            "T1 read on dyn_rmw conflicts with T0 RMW read half"
        );
        assert!(
            !idx.is_step_provably_independent(4),
            "T1 read on dyn_rmw conflicts with T0 RMW write half"
        );
        assert!(
            idx.is_step_provably_independent(5),
            "truly_local remains independent across merged traces"
        );
        assert!(
            idx.is_step_provably_independent(6),
            "read-only ro_shared remains independent across merged traces"
        );
        assert!(
            !idx.is_step_provably_independent(7),
            "T1 SyncAcquire on dyn_sync_r conflicts with T0 read"
        );

        // Same check via GlobalSharedMemory + IndependenceIndex::new_with_global.
        let mut global = GlobalSharedMemory::default();
        global.record_events(&trace1);
        global.record_events(&trace2);
        let idx_global = IndependenceIndex::new_with_global(&trace1, &global);
        assert!(!idx_global.is_step_provably_independent(1));
        assert!(!idx_global.is_step_provably_independent(2));
        assert!(!idx_global.is_step_provably_independent(3));
        assert!(!idx_global.is_step_provably_independent(4));
        assert!(idx_global.is_step_provably_independent(5));
        assert!(idx_global.is_step_provably_independent(6));
        assert!(!idx_global.is_step_provably_independent(7));

        // 2. End-to-end: Root sees `late_shared` accessed only by T0. Probe A reveals T1 also
        //    writes `late_shared`. When sibling Probe B (whose own trace still has only T0
        //    accessing `late_shared`) is expanded, GlobalSharedMemory prevents DPOR from pruning
        //    step 2 so the fork catches the race bug.
        struct DynamicSharedMemAdapter;
        impl WorkerAdapter for DynamicSharedMemAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
fork_step = cfg.get("forkFromStep")
strategy = cfg.get("strategy")
parent_events_path = cfg.get("parentEventsPath")

parent_is_branch_b = False
if parent_events_path and os.path.isfile(parent_events_path):
    with open(parent_events_path) as pf:
        parent_is_branch_b = '"detail":"branch_b"' in pf.read()

def ev(step, tid, kind, loc, res="", detail=""):
    return {"step": step, "t": step * 10, "tid": tid, "kind": kind, "op": "op", "loc": loc, "res": res, "detail": detail}

if mode == "fork" and parent_is_branch_b and fork_step == 1:
    # Only reached if GlobalSharedMemory stopped DPOR from pruning Probe B's step 2 (late_shared).
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:1", "T1", "branch_b"),
        ev(2, "T1", "MEM_WRITE", "App.java:20", "late_shared"),
        ev(3, "T1", "THREAD_END", "App.java:21"),
        ev(4, "T0", "MEM_WRITE", "App.java:2", "late_shared"),
        ev(5, "T0", "THREAD_END", "App.java:3"),
        ev(6, "T0", "RUN_END", ""),
    ]
    res = {"status": "fail", "exitCode": 1, "steps": 6, "virtualTimeNs": 60,
           "failure": {"kind": "assertion", "message": "dynamic shared resource race",
                       "step": 4, "thread": "T0", "location": None, "deadlock": None, "divergence": None}}
    code = 1
elif mode == "fork" and not parent_is_branch_b and fork_step == 0 and strategy == "starve":
    # Probe A: T1 writes `late_shared`, revealing cross-thread sharing dynamically.
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:1", "T1"),
        ev(2, "T1", "MEM_WRITE", "App.java:20", "late_shared"),
        ev(3, "T1", "THREAD_END", "App.java:21"),
        ev(4, "T0", "MEM_WRITE", "App.java:4", "t0_other"),
        ev(5, "T0", "THREAD_END", "App.java:3"),
        ev(6, "T0", "RUN_END", ""),
    ]
    res = {"status": "pass", "exitCode": 0, "steps": 6, "virtualTimeNs": 60, "failure": None}
    code = 0
elif mode == "fork" and not parent_is_branch_b and fork_step == 0 and strategy == "wakeup":
    # Probe B: own trace still has only T0 touching `late_shared` (T1 touches `t1_priv`).
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:1", "T1", "branch_b"),
        ev(2, "T0", "MEM_WRITE", "App.java:2", "late_shared"),
        ev(3, "T0", "THREAD_END", "App.java:3"),
        ev(4, "T1", "MEM_WRITE", "App.java:22", "t1_priv"),
        ev(5, "T1", "THREAD_END", "App.java:23"),
        ev(6, "T0", "RUN_END", ""),
    ]
    res = {"status": "pass", "exitCode": 0, "steps": 6, "virtualTimeNs": 60, "failure": None}
    code = 0
else:
    # Root: only T0 touches `late_shared`; T1 touches `t1_priv`.
    events = [
        ev(0, "T0", "RUN_START", ""),
        ev(1, "T0", "THREAD_CREATE", "App.java:1", "T1"),
        ev(2, "T0", "MEM_WRITE", "App.java:2", "late_shared"),
        ev(3, "T0", "THREAD_END", "App.java:3"),
        ev(4, "T1", "MEM_WRITE", "App.java:22", "t1_priv"),
        ev(5, "T1", "THREAD_END", "App.java:23"),
        ev(6, "T0", "RUN_END", ""),
    ]
    res = {"status": "pass", "exitCode": 0, "steps": 6, "virtualTimeNs": 60, "failure": None}
    code = 0

with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for e in events:
        out.write(json.dumps(e, separators=(",", ":")) + "\n")
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
sys.exit(code)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: Some(run_dir.to_path_buf()),
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let report = execute_exhaustive_check(
            &store,
            &DynamicSharedMemAdapter,
            &base_req(0),
            &ExhaustiveConfig {
                max_preemptions: 1,
                max_runs: 32,
                keep_passing: 1,
                jobs: Some(1),
                branch_probe_seeds: 2,
            },
        )
        .unwrap();

        assert!(
            report.failed >= 1,
            "dynamically discovered shared resource must disable DPOR pruning and catch race: {report:?}"
        );
    }
}
