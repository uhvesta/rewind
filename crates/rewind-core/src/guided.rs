//! Coverage-guided schedule exploration driven by happens-before causal edges.

use crate::capsule::{SyncSketchOrderingEdge, SyncSketchV1};
use crate::prng::derive_seed;
use crate::runner::{
    create_warm_pool_with_options, execute_run_with_optional_warm_pool, extract_conflict_sites,
    RunMode, RunRequest, WorkerAdapter,
};
use crate::schema::{
    classify_outcome, CanonicalEvent, EventKind, OutcomeBreakdown, OutcomeClass, RunRecord,
    StrategyKind,
};
use crate::store::RunStore;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::path::PathBuf;

const GUIDED_STRATEGIES: &[StrategyKind] = &[
    StrategyKind::Guided,
    StrategyKind::Conflict,
    StrategyKind::Starve,
    StrategyKind::Wakeup,
];

/// Causal happens-before edge extracted from a canonical event trace.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CausalEdge {
    ReadFromWriteSite {
        res: String,
        write_site: String,
        read_site: String,
    },
    LockOrderEdge {
        first_lock: String,
        second_lock: String,
        loc: String,
    },
    SyncHandoff {
        res: String,
        from_site: String,
        to_site: String,
    },
}

/// Configuration for coverage-guided schedule exploration, with optional `SyncSketchV1` guidance.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GuidedConfig {
    pub early_stop_on_match: bool,
    pub expected_signature: Option<crate::schema::ExpectedSignature>,
    pub jobs: Option<usize>,
    pub no_warm_pool: bool,
    pub sync_sketch: Option<SyncSketchV1>,
    pub sketch_path: Option<PathBuf>,
    pub sketch_window: usize,
}

impl GuidedConfig {
    /// Enable early stop once a `TargetFailure` run matches `expected_signature` (or any
    /// `TargetFailure` when `expected_signature` is `None`).
    pub fn with_early_stop(
        mut self,
        expected_signature: Option<crate::schema::ExpectedSignature>,
    ) -> Self {
        self.early_stop_on_match = true;
        self.expected_signature = expected_signature;
        self
    }

    fn effective_window(&self) -> usize {
        if self.sketch_window == 0 {
            64
        } else {
            self.sketch_window
        }
    }

    fn resolve_sketch(&self) -> Result<Option<SyncSketchV1>> {
        if let Some(ref sketch) = self.sync_sketch {
            return Ok(Some(sketch.clone()));
        }
        if let Some(ref path) = self.sketch_path {
            return Ok(Some(SyncSketchV1::read_from_file(path)?));
        }
        Ok(None)
    }
}

/// Summary of coverage-guided schedule exploration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuidedReport {
    pub total_schedules: usize,
    pub passed: usize,
    pub failed: usize,
    #[serde(default)]
    pub outcome_breakdown: OutcomeBreakdown,
    pub unique_edges: usize,
    pub read_from_edges: usize,
    pub lock_order_edges: usize,
    pub sync_handoff_edges: usize,
    pub corpus_size: usize,
    pub records: Vec<RunRecord>,
    pub retained_passing: Vec<RunRecord>,
    pub failed_runs: Vec<RunRecord>,
}

fn event_site(ev: &CanonicalEvent) -> String {
    if !ev.loc.is_empty() {
        ev.loc.clone()
    } else if !ev.op.is_empty() {
        ev.op.clone()
    } else {
        ev.tid.clone()
    }
}

/// Extract happens-before causal edges from a canonical event stream.
///
/// Captures:
/// - Cross-thread read-from-write sites (`MemWrite` -> `MemRead` on the same `res`),
/// - Per-thread lock acquisition nesting edges (`SyncAcquire` while holding `SyncAcquire` locks),
/// - Synchronization and thread-spawn handoffs (`SyncRelease` -> `SyncAcquire`, `ThreadCreate` -> `ThreadStart`).
pub fn extract_causal_edges(events: &[CanonicalEvent]) -> BTreeSet<CausalEdge> {
    let mut edges = BTreeSet::new();
    let mut last_write_by_res: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut held_locks: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut last_release_by_res: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut thread_create_sites: BTreeMap<String, (String, String)> = BTreeMap::new();

    for ev in events {
        let site = event_site(ev);
        match ev.kind {
            EventKind::MemWrite => {
                if !ev.res.is_empty() && !ev.tid.is_empty() {
                    last_write_by_res.insert(ev.res.clone(), (ev.tid.clone(), site));
                }
            }
            EventKind::MemRead => {
                if !ev.res.is_empty() && !ev.tid.is_empty() {
                    if let Some((write_tid, write_site)) = last_write_by_res.get(&ev.res) {
                        if write_tid != &ev.tid {
                            edges.insert(CausalEdge::ReadFromWriteSite {
                                res: ev.res.clone(),
                                write_site: write_site.clone(),
                                read_site: site,
                            });
                        }
                    }
                }
            }
            EventKind::SyncAcquire => {
                if !ev.res.is_empty() && !ev.tid.is_empty() {
                    if let Some((from_tid, from_site)) = last_release_by_res.get(&ev.res) {
                        if from_tid != &ev.tid {
                            edges.insert(CausalEdge::SyncHandoff {
                                res: ev.res.clone(),
                                from_site: from_site.clone(),
                                to_site: site.clone(),
                            });
                        }
                    }
                    let stack = held_locks.entry(ev.tid.clone()).or_default();
                    for held in stack.iter() {
                        if held != &ev.res {
                            edges.insert(CausalEdge::LockOrderEdge {
                                first_lock: held.clone(),
                                second_lock: ev.res.clone(),
                                loc: site.clone(),
                            });
                        }
                    }
                    stack.push(ev.res.clone());
                }
            }
            EventKind::SyncRelease => {
                if !ev.res.is_empty() && !ev.tid.is_empty() {
                    last_release_by_res.insert(ev.res.clone(), (ev.tid.clone(), site));
                    if let Some(stack) = held_locks.get_mut(&ev.tid) {
                        if let Some(pos) = stack.iter().rposition(|l| l == &ev.res) {
                            stack.remove(pos);
                        }
                    }
                }
            }
            EventKind::ThreadCreate => {
                if !ev.res.is_empty() {
                    thread_create_sites.insert(ev.res.clone(), (ev.tid.clone(), site));
                }
            }
            EventKind::ThreadStart => {
                if !ev.tid.is_empty() {
                    if let Some((creator_tid, from_site)) = thread_create_sites.get(&ev.tid) {
                        if creator_tid != &ev.tid {
                            edges.insert(CausalEdge::SyncHandoff {
                                res: ev.tid.clone(),
                                from_site: from_site.clone(),
                                to_site: site,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    edges
}

fn collect_edge_sites<'a>(edges: impl IntoIterator<Item = &'a CausalEdge>) -> BTreeSet<String> {
    let mut sites = BTreeSet::new();
    for edge in edges {
        match edge {
            CausalEdge::ReadFromWriteSite {
                res,
                write_site,
                read_site,
            } => {
                sites.insert(res.clone());
                sites.insert(write_site.clone());
                sites.insert(read_site.clone());
            }
            CausalEdge::LockOrderEdge {
                first_lock,
                second_lock,
                loc,
            } => {
                sites.insert(first_lock.clone());
                sites.insert(second_lock.clone());
                sites.insert(loc.clone());
            }
            CausalEdge::SyncHandoff {
                res,
                from_site,
                to_site,
            } => {
                sites.insert(res.clone());
                sites.insert(from_site.clone());
                sites.insert(to_site.clone());
            }
        }
    }
    sites.remove("");
    sites
}

fn near_sketch_edges(sketch: &SyncSketchV1, window: usize) -> Vec<SyncSketchOrderingEdge> {
    let win = if window == 0 {
        sketch.window_size.unwrap_or(64)
    } else {
        window as u64
    };
    let anchor = sketch
        .failure_seq
        .unwrap_or_else(|| sketch.events.iter().map(|e| e.seq).max().unwrap_or(0));
    sketch
        .derive_ordering_edges()
        .into_iter()
        .filter(|e| e.from_seq.abs_diff(anchor) <= win || e.to_seq.abs_diff(anchor) <= win)
        .collect()
}

/// Score a canonical event trace against a Tier 2 `SyncSketchV1` near `failure_seq`.
///
/// Higher scores indicate traces whose causal edges (`SyncHandoff`, `LockOrderEdge`,
/// `ReadFromWriteSite`) or synchronization `loc`/`resource` sequences align with the sketch.
pub fn score_events_against_sketch(
    events: &[CanonicalEvent],
    sketch: &SyncSketchV1,
    window: usize,
) -> usize {
    let effective_window = if window == 0 {
        sketch.window_size.unwrap_or(64) as usize
    } else {
        window
    };

    let near_events = sketch.near_failure_events(effective_window);
    let sketch_edges = near_sketch_edges(sketch, effective_window);
    if near_events.is_empty() && sketch_edges.is_empty() {
        return 0;
    }

    let mut near_locs: BTreeSet<String> = BTreeSet::new();
    let mut near_resources: BTreeSet<String> = BTreeSet::new();
    let mut sketch_site_order: Vec<String> = Vec::new();

    for ev in &near_events {
        if let Some(loc) = ev.loc.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            near_locs.insert(loc.to_string());
            if sketch_site_order.last().map(String::as_str) != Some(loc) {
                sketch_site_order.push(loc.to_string());
            }
        }
        if let Some(res) = ev
            .resource
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            near_resources.insert(res.to_string());
        }
    }

    for edge in &sketch_edges {
        if let Some(loc) = edge
            .from_loc
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            near_locs.insert(loc.to_string());
        }
        if let Some(loc) = edge
            .to_loc
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            near_locs.insert(loc.to_string());
        }
        if let Some(res) = edge
            .resource
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            near_resources.insert(res.to_string());
        }
    }

    let mut score = 0usize;
    let causal_edges = extract_causal_edges(events);
    for edge in &causal_edges {
        match edge {
            CausalEdge::SyncHandoff {
                res,
                from_site,
                to_site,
            } => {
                let mut best = 0usize;
                for se in &sketch_edges {
                    let from_match = se.from_loc.as_deref() == Some(from_site.as_str());
                    let to_match = se.to_loc.as_deref() == Some(to_site.as_str());
                    let res_match = se.resource.as_deref() == Some(res.as_str());
                    if (from_match && to_match) || (res_match && (from_match || to_match)) {
                        best = best.max(4);
                    } else if res_match {
                        best = best.max(2);
                    }
                }
                if best == 0 && (near_locs.contains(from_site) || near_locs.contains(to_site)) {
                    best = 1;
                }
                score += best;
            }
            CausalEdge::LockOrderEdge {
                first_lock,
                second_lock,
                loc,
            } => {
                let pair_key = format!("{first_lock}->{second_lock}");
                let exact = sketch_edges.iter().any(|se| {
                    se.edge_kind == "lock_order"
                        && se.resource.as_deref() == Some(pair_key.as_str())
                });
                if exact {
                    score += 4;
                } else if near_resources.contains(first_lock) && near_resources.contains(second_lock)
                {
                    score += 2;
                } else if near_locs.contains(loc)
                    || near_resources.contains(first_lock)
                    || near_resources.contains(second_lock)
                {
                    score += 1;
                }
            }
            CausalEdge::ReadFromWriteSite {
                res,
                write_site,
                read_site,
            } => {
                if near_locs.contains(write_site) {
                    score += 2;
                }
                if near_locs.contains(read_site) {
                    score += 2;
                }
                if near_resources.contains(res) {
                    score += 2;
                }
            }
        }
    }

    let mut matched_locs: BTreeSet<&str> = BTreeSet::new();
    let mut matched_resources: BTreeSet<&str> = BTreeSet::new();
    let mut order_cursor = 0usize;

    for ev in events {
        let is_sync_or_mem = matches!(
            ev.kind,
            EventKind::SyncTry
                | EventKind::SyncAcquire
                | EventKind::SyncBlock
                | EventKind::SyncRelease
                | EventKind::ThreadStart
                | EventKind::ThreadEnd
                | EventKind::MemRead
                | EventKind::MemWrite
        );
        if !is_sync_or_mem {
            continue;
        }
        if !ev.loc.is_empty() && near_locs.contains(&ev.loc) {
            matched_locs.insert(ev.loc.as_str());
            while order_cursor < sketch_site_order.len()
                && sketch_site_order[order_cursor] != ev.loc
            {
                order_cursor += 1;
            }
            if order_cursor < sketch_site_order.len() && sketch_site_order[order_cursor] == ev.loc
            {
                order_cursor += 1;
                score += 1;
            }
        }
        if !ev.res.is_empty() && near_resources.contains(&ev.res) {
            matched_resources.insert(ev.res.as_str());
        }
    }

    score + matched_locs.len() + matched_resources.len()
}

fn prioritized_fork_steps_with_sketch(
    events: &[CanonicalEvent],
    novel_sites: &BTreeSet<String>,
    sketch_sites: &BTreeSet<String>,
) -> Vec<u64> {
    let mut active: BTreeSet<&str> = BTreeSet::new();
    let mut seen_tids: BTreeSet<&str> = BTreeSet::new();
    let mut prev_tid: Option<&str> = None;
    let mut best_by_fork: BTreeMap<u64, u32> = BTreeMap::new();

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
        );

        if ev.step >= 1
            && (active.len() >= 2 || switched || (seen_tids.len() >= 2 && is_sync_or_mem))
        {
            let fork_step = ev.step.saturating_sub(1);
            let mut bias = 0u32;
            if (!ev.loc.is_empty() && novel_sites.contains(&ev.loc))
                || (!ev.res.is_empty() && novel_sites.contains(&ev.res))
            {
                bias += 4;
            }
            if (!ev.loc.is_empty() && sketch_sites.contains(&ev.loc))
                || (!ev.res.is_empty() && sketch_sites.contains(&ev.res))
            {
                bias += 6;
            }
            if is_sync_or_mem {
                bias += 2;
            }
            if active.len() >= 2 {
                bias += 1;
            }
            let entry = best_by_fork.entry(fork_step).or_insert(0);
            if bias > *entry {
                *entry = bias;
            }
        }

        if ev.kind == EventKind::ThreadEnd && !ev.tid.is_empty() {
            active.remove(ev.tid.as_str());
        }
        if !ev.tid.is_empty() {
            prev_tid = Some(ev.tid.as_str());
        }
    }

    let mut ranked: Vec<(u32, u64)> = best_by_fork
        .into_iter()
        .map(|(fork_step, bias)| (bias, fork_step))
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, step)| step).collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CorpusEntry {
    run_id: String,
    run_dir: PathBuf,
    novel_edges: usize,
    sketch_score: usize,
    fork_steps: Vec<u64>,
    conflict_sites: Vec<String>,
    cursor: usize,
    seq_id: usize,
}

impl CorpusEntry {
    fn priority_score(&self) -> usize {
        let round = if self.fork_steps.is_empty() {
            0
        } else {
            self.cursor / self.fork_steps.len()
        };
        self.novel_edges
            .saturating_add(self.sketch_score.saturating_mul(2))
            .saturating_sub(round)
    }

    fn has_next_mutation(&self) -> bool {
        self.cursor < self.fork_steps.len().saturating_mul(GUIDED_STRATEGIES.len())
    }
}

impl Ord for CorpusEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority_score()
            .cmp(&other.priority_score())
            .then_with(|| Reverse(self.cursor).cmp(&Reverse(other.cursor)))
            .then_with(|| Reverse(self.seq_id).cmp(&Reverse(other.seq_id)))
    }
}

impl PartialOrd for CorpusEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn load_events(store: &RunStore, run_id: &str) -> (Option<PathBuf>, Vec<CanonicalEvent>) {
    let Ok((_, run_dir)) = store.resolve_run(run_id) else {
        return (None, Vec::new());
    };
    let events = store
        .read_run_events(&run_dir)
        .map(|(evs, _)| evs)
        .unwrap_or_default();
    (Some(run_dir), events)
}

fn count_edge_kinds(edges: &BTreeSet<CausalEdge>) -> (usize, usize, usize) {
    let mut rf = 0usize;
    let mut lo = 0usize;
    let mut sh = 0usize;
    for edge in edges {
        match edge {
            CausalEdge::ReadFromWriteSite { .. } => rf += 1,
            CausalEdge::LockOrderEdge { .. } => lo += 1,
            CausalEdge::SyncHandoff { .. } => sh += 1,
        }
    }
    (rf, lo, sh)
}

/// Execute coverage-guided schedule exploration using causal edge novelty prioritization.
pub fn execute_guided_check(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_seeds: u64,
    keep_passing: usize,
) -> Result<GuidedReport> {
    execute_guided_check_with_config(
        store,
        adapter,
        template_req,
        num_seeds,
        keep_passing,
        &GuidedConfig::default(),
    )
}

/// Execute coverage-guided schedule exploration with optional `SyncSketchV1` steering.
pub fn execute_guided_check_with_config(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_seeds: u64,
    keep_passing: usize,
    config: &GuidedConfig,
) -> Result<GuidedReport> {
    if num_seeds == 0 {
        return Ok(GuidedReport {
            total_schedules: 0,
            passed: 0,
            failed: 0,
            outcome_breakdown: OutcomeBreakdown::default(),
            unique_edges: 0,
            read_from_edges: 0,
            lock_order_edges: 0,
            sync_handoff_edges: 0,
            corpus_size: 0,
            records: Vec::new(),
            retained_passing: Vec::new(),
            failed_runs: Vec::new(),
        });
    }

    let sketch = config.resolve_sketch()?;
    let sketch_window = config.effective_window();
    let sketch_sites: BTreeSet<String> = sketch
        .as_ref()
        .map(|s| s.near_failure_sites(sketch_window).into_iter().collect())
        .unwrap_or_default();

    let mut global_edges: BTreeSet<CausalEdge> = BTreeSet::new();
    let mut heap: BinaryHeap<CorpusEntry> = BinaryHeap::new();
    let mut records: Vec<RunRecord> = Vec::new();
    let mut corpus_size = 0usize;
    let mut next_seq_id = 0usize;

    // Seed 0 establishes the initial trace and edge corpus.
    let mut seed0_req = template_req.clone();
    seed0_req.pass_fast = false;
    seed0_req.no_cache = true;
    if !sketch_sites.is_empty() {
        let mut initial_conflicts: BTreeSet<String> =
            seed0_req.conflict_sites.iter().cloned().collect();
        initial_conflicts.extend(sketch_sites.iter().cloned());
        seed0_req.conflict_sites = initial_conflicts.into_iter().collect();
    }
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    let jobs = config.jobs.unwrap_or(1).max(1).min(num_seeds as usize);
    let pool = create_warm_pool_with_options(
        adapter,
        &seed0_req,
        num_seeds as usize,
        Some(jobs),
        config.no_warm_pool,
        true,
    )?;
    let stop = AtomicBool::new(false);
    let run = |idx, req: &RunRequest| -> Result<RunRecord> {
        let rec = execute_run_with_optional_warm_pool(store, adapter, req, idx, pool.as_ref())?;
        if config.early_stop_on_match
            && classify_outcome(&rec) == OutcomeClass::TargetFailure
            && crate::prove::expected_signature_matches_run(
                config.expected_signature.as_ref(),
                &rec,
            )
            .unwrap_or(true)
        {
            stop.store(true, AtomicOrdering::Release);
        }
        Ok(rec)
    };
    let seed0_rec = run(0, &seed0_req)?;
    records.push(seed0_rec.clone());

    if !stop.load(AtomicOrdering::Acquire) {
        let (seed0_dir_opt, seed0_events) = load_events(store, &seed0_rec.run_id);
        let seed0_edges = extract_causal_edges(&seed0_events);
        let seed0_novel: Vec<CausalEdge> = seed0_edges.difference(&global_edges).cloned().collect();
        for edge in &seed0_novel {
            global_edges.insert(edge.clone());
        }
        let seed0_sketch_score = sketch
            .as_ref()
            .map_or(0, |s| score_events_against_sketch(&seed0_events, s, sketch_window));
        let mut best_sketch_score = seed0_sketch_score;

        if let Some(seed0_dir) = seed0_dir_opt {
            let novel_sites = collect_edge_sites(&seed0_novel);
            let fork_steps =
                prioritized_fork_steps_with_sketch(&seed0_events, &novel_sites, &sketch_sites);
            let mut conflict_sites: BTreeSet<String> = novel_sites;
            conflict_sites.extend(sketch_sites.iter().cloned());
            conflict_sites.extend(extract_conflict_sites(&seed0_events));

            corpus_size += 1;
            let entry = CorpusEntry {
                run_id: seed0_rec.run_id,
                run_dir: seed0_dir,
                novel_edges: seed0_novel.len().max(1),
                sketch_score: seed0_sketch_score,
                fork_steps,
                conflict_sites: conflict_sites.into_iter().collect(),
                cursor: 0,
                seq_id: next_seq_id,
            };
            next_seq_id += 1;
            if entry.has_next_mutation() {
                heap.push(entry);
            }
        }

        // Generate mutations serially and merge completed runs in seed order.
        while (records.len() as u64) < num_seeds && !stop.load(AtomicOrdering::Acquire) {
            let start = records.len();
            let mut batch = Vec::new();
            for step_idx in start..start.saturating_add(jobs).min(num_seeds as usize) {
                let req = if let Some(mut parent) = heap.pop() {
                    let n_steps = parent.fork_steps.len();
                    let round = parent.cursor / n_steps;
                    let fork_idx = parent.cursor % n_steps;
                    let strat_idx = (fork_idx + round) % GUIDED_STRATEGIES.len();
                    let fork_step = parent.fork_steps[fork_idx];
                    let strategy = GUIDED_STRATEGIES[strat_idx];
                    let fork_seed = derive_seed(template_req.seed, fork_step, step_idx);

                    let mut child_req = template_req.clone();
                    child_req.mode = RunMode::Fork {
                        parent_run_id: parent.run_id.clone(),
                        parent_dir: parent.run_dir.clone(),
                        from_step: fork_step,
                    };
                    child_req.strategy = strategy;
                    child_req.seed = fork_seed;
                    child_req.conflict_sites = parent.conflict_sites.clone();
                    child_req.pass_fast = false;
                    child_req.no_cache = true;

                    parent.cursor += 1;
                    if parent.has_next_mutation() {
                        heap.push(parent);
                    }
                    child_req
                } else {
                    let mut fallback_req = template_req.clone();
                    fallback_req.strategy = StrategyKind::Guided;
                    fallback_req.seed = template_req.seed.wrapping_add(step_idx as u64);
                    let mut fallback_conflicts = collect_edge_sites(&global_edges);
                    fallback_conflicts.extend(sketch_sites.iter().cloned());
                    fallback_req.conflict_sites = fallback_conflicts.into_iter().collect();
                    fallback_req.pass_fast = false;
                    fallback_req.no_cache = true;
                    fallback_req
                };

                batch.push((step_idx, req));
            }
            let completed = if batch.len() == 1 {
                vec![run(start, &batch[0].1)?]
            } else {
                std::thread::scope(|scope| {
                    let handles: Vec<_> = batch
                        .iter()
                        .map(|(idx, req)| {
                            scope.spawn(|| {
                                if stop.load(AtomicOrdering::Acquire) {
                                    None
                                } else {
                                    Some(run(*idx, req))
                                }
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .filter_map(|h| h.join().expect("guided worker panicked"))
                        .collect::<Result<Vec<_>>>()
                })?
            };
            for child_rec in completed {
                records.push(child_rec.clone());
                if stop.load(AtomicOrdering::Acquire) {
                    continue;
                }
                let (child_dir_opt, child_events) = load_events(store, &child_rec.run_id);

                let child_edges = extract_causal_edges(&child_events);
                let novel: Vec<CausalEdge> = child_edges.difference(&global_edges).cloned().collect();
                let child_sketch_score = sketch.as_ref().map_or(0, |s| {
                    score_events_against_sketch(&child_events, s, sketch_window)
                });
                let sketch_improved = child_sketch_score > best_sketch_score;
                if sketch_improved {
                    best_sketch_score = child_sketch_score;
                }

                if !novel.is_empty() || sketch_improved {
                    for edge in &novel {
                        global_edges.insert(edge.clone());
                    }
                    if let Some(child_dir) = child_dir_opt {
                        let novel_sites = collect_edge_sites(&novel);
                        let fork_steps = prioritized_fork_steps_with_sketch(
                            &child_events,
                            &novel_sites,
                            &sketch_sites,
                        );
                        let mut conflict_sites = novel_sites;
                        conflict_sites.extend(sketch_sites.iter().cloned());
                        conflict_sites.extend(extract_conflict_sites(&child_events));

                        corpus_size += 1;
                        let entry = CorpusEntry {
                            run_id: child_rec.run_id,
                            run_dir: child_dir,
                            novel_edges: novel.len(),
                            sketch_score: child_sketch_score,
                            fork_steps,
                            conflict_sites: conflict_sites.into_iter().collect(),
                            cursor: 0,
                            seq_id: next_seq_id,
                        };
                        next_seq_id += 1;
                        if entry.has_next_mutation() {
                            heap.push(entry);
                        }
                    }
                }
            }
        }
    }

    let mut outcome_breakdown = OutcomeBreakdown::default();
    let mut retained_passing = Vec::new();
    let mut failed_runs = Vec::new();

    for rec in &records {
        let outcome = classify_outcome(rec);
        outcome_breakdown.add_outcome(outcome);
        match outcome {
            OutcomeClass::TargetPass => {
                if retained_passing.len() < keep_passing {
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
    let (read_from_edges, lock_order_edges, sync_handoff_edges) = count_edge_kinds(&global_edges);

    Ok(GuidedReport {
        total_schedules: records.len(),
        passed,
        failed,
        outcome_breakdown,
        unique_edges: global_edges.len(),
        read_from_edges,
        lock_order_edges,
        sync_handoff_edges,
        corpus_size,
        records,
        retained_passing,
        failed_runs,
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

    fn ev(step: u64, tid: &str, kind: EventKind, loc: &str, res: &str) -> CanonicalEvent {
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
            runtime: RuntimeKind::Python,
            target: "tests/test_guided.py::test_race".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Guided,
            seed,
            depth: 3,
            max_steps: 200,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:beef".to_string(),
            runtime_version: "3.12.0".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "pytest".to_string(),
            preempt_on: "line".to_string(),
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

    #[test]
    fn extract_causal_edges_covers_read_from_lock_order_and_handoffs() {
        let events = vec![
            ev(0, "T0", EventKind::RunStart, "", ""),
            ev(1, "T0", EventKind::ThreadCreate, "main.py:10", "T1"),
            ev(2, "T0", EventKind::SyncAcquire, "main.py:11", "L1"),
            ev(3, "T0", EventKind::SyncAcquire, "main.py:12", "L2"),
            ev(4, "T0", EventKind::MemWrite, "main.py:13", "shared"),
            ev(5, "T0", EventKind::SyncRelease, "main.py:14", "L2"),
            ev(6, "T0", EventKind::SyncRelease, "main.py:15", "L1"),
            ev(7, "T1", EventKind::ThreadStart, "worker.py:1", ""),
            ev(8, "T1", EventKind::SyncAcquire, "worker.py:2", "L1"),
            ev(9, "T1", EventKind::MemRead, "worker.py:3", "shared"),
            ev(10, "T1", EventKind::SyncRelease, "worker.py:4", "L1"),
        ];

        let edges = extract_causal_edges(&events);
        assert!(edges.contains(&CausalEdge::ReadFromWriteSite {
            res: "shared".to_string(),
            write_site: "main.py:13".to_string(),
            read_site: "worker.py:3".to_string(),
        }));
        assert!(edges.contains(&CausalEdge::LockOrderEdge {
            first_lock: "L1".to_string(),
            second_lock: "L2".to_string(),
            loc: "main.py:12".to_string(),
        }));
        assert!(edges.contains(&CausalEdge::SyncHandoff {
            res: "T1".to_string(),
            from_site: "main.py:10".to_string(),
            to_site: "worker.py:1".to_string(),
        }));
        assert!(edges.contains(&CausalEdge::SyncHandoff {
            res: "L1".to_string(),
            from_site: "main.py:15".to_string(),
            to_site: "worker.py:2".to_string(),
        }));
        assert_eq!(edges.len(), 4);
    }

    #[test]
    fn guided_prioritizes_novel_edge_parent_and_discovers_deep_failure() {
        /// Mock adapter:
        /// - Seed 0 (mode=run): produces 1 ThreadCreate->ThreadStart handoff, passes.
        /// - Forking from seed 0 (parent has no "stage1" detail): discovers stage1 (3 new edges:
        ///   ReadFromWriteSite + LockOrderEdge + SyncHandoff) when fork_step == 1, passes.
        /// - Forking from stage1 parent (parent has "stage1" detail): hits failure when
        ///   fork_step == 2 and strategy == "conflict" (or any strategy at fork_step == 2).
        struct GuidedMockAdapter;
        impl WorkerAdapter for GuidedMockAdapter {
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
parent_events=$(sed -n 's/.*"parentEventsPath": *"\([^"]*\)".*/\1/p' "$cfg")

if [ "$mode" = "run" ] || [ -z "$fork_step" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"app.py:10","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"app.py:11","res":"buf","detail":""}
{"step":3,"t":30,"tid":"T0","kind":"THREAD_END","op":"end","loc":"app.py:12","res":"","detail":""}
{"step":4,"t":40,"tid":"T1","kind":"THREAD_START","op":"start","loc":"app.py:20","res":"","detail":""}
{"step":5,"t":50,"tid":"T1","kind":"THREAD_END","op":"end","loc":"app.py:21","res":"","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":5,"virtualTimeNs":50,"failure":null}
EOF
  exit 0
fi

if [ -n "$parent_events" ] && grep -q '"detail":"stage1"' "$parent_events"; then
  if [ "$fork_step" = "2" ]; then
    cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"app.py:10","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"THREAD_START","op":"start","loc":"app.py:20","res":"","detail":"stage1"}
{"step":3,"t":30,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"app.py:22","res":"buf","detail":"stage2"}
{"step":4,"t":40,"tid":"T0","kind":"MEM_READ","op":"read","loc":"app.py:15","res":"buf","detail":""}
EOF
    cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":40,"failure":{"kind":"assertion","message":"AssertionError: stale buf","step":4,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
    exit 1
  fi
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"app.py:10","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"THREAD_START","op":"start","loc":"app.py:20","res":"","detail":"stage1"}
{"step":3,"t":30,"tid":"T0","kind":"SYNC_ACQUIRE","op":"acquire","loc":"app.py:12","res":"M1","detail":""}
{"step":4,"t":40,"tid":"T0","kind":"SYNC_ACQUIRE","op":"acquire","loc":"app.py:13","res":"M2","detail":""}
{"step":5,"t":50,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"app.py:14","res":"buf","detail":""}
{"step":6,"t":60,"tid":"T0","kind":"SYNC_RELEASE","op":"release","loc":"app.py:15","res":"M2","detail":""}
{"step":7,"t":70,"tid":"T0","kind":"SYNC_RELEASE","op":"release","loc":"app.py:16","res":"M1","detail":""}
{"step":8,"t":80,"tid":"T1","kind":"SYNC_ACQUIRE","op":"acquire","loc":"app.py:25","res":"M1","detail":""}
{"step":9,"t":90,"tid":"T1","kind":"MEM_READ","op":"read","loc":"app.py:26","res":"buf","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":9,"virtualTimeNs":90,"failure":null}
EOF
  exit 0
fi

if [ "$fork_step" = "1" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"app.py:10","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"THREAD_START","op":"start","loc":"app.py:20","res":"","detail":"stage1"}
{"step":3,"t":30,"tid":"T0","kind":"SYNC_ACQUIRE","op":"acquire","loc":"app.py:12","res":"M1","detail":""}
{"step":4,"t":40,"tid":"T0","kind":"SYNC_ACQUIRE","op":"acquire","loc":"app.py:13","res":"M2","detail":""}
{"step":5,"t":50,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"app.py:14","res":"buf","detail":""}
{"step":6,"t":60,"tid":"T0","kind":"SYNC_RELEASE","op":"release","loc":"app.py:15","res":"M2","detail":""}
{"step":7,"t":70,"tid":"T0","kind":"SYNC_RELEASE","op":"release","loc":"app.py:16","res":"M1","detail":""}
{"step":8,"t":80,"tid":"T1","kind":"SYNC_ACQUIRE","op":"acquire","loc":"app.py:25","res":"M1","detail":""}
{"step":9,"t":90,"tid":"T1","kind":"MEM_READ","op":"read","loc":"app.py:26","res":"buf","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":9,"virtualTimeNs":90,"failure":null}
EOF
  exit 0
fi

# Fallback equivalent trace
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"app.py:10","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"THREAD_START","op":"start","loc":"app.py:20","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":20,"failure":null}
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
        let rep = execute_guided_check(&store, &GuidedMockAdapter, &base_req(0), 6, 1).unwrap();

        assert_eq!(rep.total_schedules, 6);
        assert!(rep.unique_edges >= 4);
        assert!(rep.read_from_edges >= 1);
        assert!(rep.lock_order_edges >= 1);
        assert!(rep.sync_handoff_edges >= 1);
        assert!(rep.corpus_size >= 2);
        assert!(rep.failed >= 1);
        assert_eq!(rep.retained_passing.len(), 1);
        // Retained passing (1) + failed runs + non-target diagnostic runs are kept in store; extra passing runs deleted.
        let listed = store.list_runs(None, None, 100).unwrap();
        assert_eq!(
            listed.len(),
            1 + rep.failed_runs.len() + rep.outcome_breakdown.invalid_runs()
        );
    }

    #[test]
    fn guided_classifies_all_six_outcomes_into_breakdown_and_excludes_non_target_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct SixOutcomeGuidedAdapter {
            calls: std::sync::Arc<AtomicUsize>,
        }
        impl WorkerAdapter for SixOutcomeGuidedAdapter {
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
{{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"g.py:1","res":"","detail":""}}
EOF
case "$idx" in
  0)
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}}
EOF
    exit 0
    ;;
  1)
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{{"kind":"assertion","message":"real bug","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 1
    ;;
  2)
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"divergence","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{{"kind":"divergence","message":"replay diverged","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
    exit 1
    ;;
  3)
    cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"timeout","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{{"kind":"wall_timeout","message":"wall clock exceeded","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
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
{{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"targetReached":false,"failure":null}}
EOF
    exit 0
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
        let adapter = SixOutcomeGuidedAdapter {
            calls: std::sync::Arc::new(AtomicUsize::new(0)),
        };
        let rep = execute_guided_check(&store, &adapter, &base_req(0), 6, 1).unwrap();

        assert_eq!(rep.total_schedules, 6);
        assert_eq!(rep.passed, 1);
        assert_eq!(rep.failed, 1);
        assert_eq!(rep.retained_passing.len(), 1);
        assert_eq!(rep.failed_runs.len(), 1);
        assert_eq!(rep.outcome_breakdown.target_pass, 1);
        assert_eq!(rep.outcome_breakdown.target_failure, 1);
        assert_eq!(rep.outcome_breakdown.instrumentation_abort, 1);
        assert_eq!(rep.outcome_breakdown.environment_failure, 1);
        assert_eq!(rep.outcome_breakdown.harness_error, 1);
        assert_eq!(rep.outcome_breakdown.target_not_reached, 1);

        let cfg = GuidedConfig {
            early_stop_on_match: true,
            expected_signature: Some(crate::schema::ExpectedSignature::from_exprs(&[
                "assert:real bug".into(),
            ])),
            jobs: Some(2),
            ..Default::default()
        };
        for (initial, max) in [(0, 3), (1, 1)] {
            adapter.calls.store(initial, Ordering::SeqCst);
            let report = execute_guided_check_with_config(
                &store,
                &adapter,
                &base_req(100 + initial as u64),
                6,
                1,
                &cfg,
            )
            .unwrap();
            assert_eq!(report.failed, 1);
            assert!(report.total_schedules <= max);
        }
    }

    #[test]
    fn score_events_against_sketch_rewards_matching_edges_and_near_window_sites() {
        use crate::capsule::{
            SyncSketchEvent, SyncSketchEventKind, SyncSketchV1, SYNC_SKETCH_SCHEMA_VERSION,
        };

        let sketch = SyncSketchV1 {
            schema_version: SYNC_SKETCH_SCHEMA_VERSION.to_string(),
            target: Some("RaceTest#test".to_string()),
            failure_seq: Some(50),
            window_size: Some(10),
            dropped_events: 0,
            events: vec![
                SyncSketchEvent {
                    seq: 1,
                    logical_clock: 1,
                    tid: "T0".to_string(),
                    kind: SyncSketchEventKind::LockAcquire,
                    resource: Some("FAR_LOCK".to_string()),
                    loc: Some("Far.java:9".to_string()),
                    peer_tid: None,
                    task_id: None,
                    detail: None,
                },
                SyncSketchEvent {
                    seq: 2,
                    logical_clock: 2,
                    tid: "T0".to_string(),
                    kind: SyncSketchEventKind::LockRelease,
                    resource: Some("FAR_LOCK".to_string()),
                    loc: Some("Far.java:10".to_string()),
                    peer_tid: None,
                    task_id: None,
                    detail: None,
                },
                SyncSketchEvent {
                    seq: 42,
                    logical_clock: 2,
                    tid: "T0".to_string(),
                    kind: SyncSketchEventKind::LockAcquire,
                    resource: Some("M1".to_string()),
                    loc: Some("Race.java:12".to_string()),
                    peer_tid: None,
                    task_id: None,
                    detail: None,
                },
                SyncSketchEvent {
                    seq: 43,
                    logical_clock: 3,
                    tid: "T0".to_string(),
                    kind: SyncSketchEventKind::LockRelease,
                    resource: Some("M1".to_string()),
                    loc: Some("Race.java:14".to_string()),
                    peer_tid: None,
                    task_id: None,
                    detail: None,
                },
                SyncSketchEvent {
                    seq: 45,
                    logical_clock: 4,
                    tid: "T1".to_string(),
                    kind: SyncSketchEventKind::LockAcquire,
                    resource: Some("M1".to_string()),
                    loc: Some("Race.java:25".to_string()),
                    peer_tid: None,
                    task_id: None,
                    detail: None,
                },
            ],
            edges: Vec::new(),
        };

        let matching_events = vec![
            ev(1, "T0", EventKind::SyncAcquire, "Race.java:12", "M1"),
            ev(2, "T0", EventKind::SyncRelease, "Race.java:14", "M1"),
            ev(3, "T1", EventKind::SyncAcquire, "Race.java:25", "M1"),
        ];
        let unrelated_events = vec![
            ev(1, "T0", EventKind::SyncAcquire, "Other.java:1", "OTHER"),
            ev(2, "T0", EventKind::SyncRelease, "Other.java:2", "OTHER"),
        ];
        let far_events = vec![ev(1, "T0", EventKind::SyncAcquire, "Far.java:9", "FAR_LOCK")];

        let match_score = score_events_against_sketch(&matching_events, &sketch, 10);
        let unrelated_score = score_events_against_sketch(&unrelated_events, &sketch, 10);
        let far_score = score_events_against_sketch(&far_events, &sketch, 10);

        assert!(match_score > 0);
        assert_eq!(unrelated_score, 0);
        assert_eq!(far_score, 0);
        assert!(match_score > far_score);
    }

    #[test]
    fn guided_with_sketch_seeds_conflicts_prioritizes_sketch_fork_steps_and_admits_sketch_improved_children() {
        use crate::capsule::{
            SyncSketchEvent, SyncSketchEventKind, SyncSketchV1, SYNC_SKETCH_SCHEMA_VERSION,
        };
        use std::sync::{Arc, Mutex};

        let sketch = SyncSketchV1 {
            schema_version: SYNC_SKETCH_SCHEMA_VERSION.to_string(),
            target: Some("RaceTest#test".to_string()),
            failure_seq: Some(20),
            window_size: Some(20),
            dropped_events: 0,
            events: vec![
                SyncSketchEvent {
                    seq: 10,
                    logical_clock: 1,
                    tid: "T0".to_string(),
                    kind: SyncSketchEventKind::LockAcquire,
                    resource: Some("SKETCH_LOCK".to_string()),
                    loc: Some("app.py:42".to_string()),
                    peer_tid: None,
                    task_id: None,
                    detail: None,
                },
                SyncSketchEvent {
                    seq: 12,
                    logical_clock: 2,
                    tid: "T0".to_string(),
                    kind: SyncSketchEventKind::LockRelease,
                    resource: Some("SKETCH_LOCK".to_string()),
                    loc: Some("app.py:43".to_string()),
                    peer_tid: None,
                    task_id: None,
                    detail: None,
                },
                SyncSketchEvent {
                    seq: 15,
                    logical_clock: 3,
                    tid: "T1".to_string(),
                    kind: SyncSketchEventKind::LockAcquire,
                    resource: Some("SKETCH_LOCK".to_string()),
                    loc: Some("app.py:80".to_string()),
                    peer_tid: None,
                    task_id: None,
                    detail: None,
                },
            ],
            edges: Vec::new(),
        };

        let dir = tempdir().unwrap();
        let sketch_path = dir.path().join("sync-sketch-v1.json");
        std::fs::write(&sketch_path, serde_json::to_string_pretty(&sketch).unwrap()).unwrap();

        #[derive(Clone)]
        struct SketchMockAdapter {
            seen_conflicts: Arc<Mutex<Vec<Vec<String>>>>,
            seen_fork_steps: Arc<Mutex<Vec<Option<u64>>>>,
        }
        impl WorkerAdapter for SketchMockAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.seen_conflicts
                    .lock()
                    .unwrap()
                    .push(req.conflict_sites.clone());
                let fork_step = match &req.mode {
                    RunMode::Fork { from_step, .. } => Some(*from_step),
                    _ => None,
                };
                self.seen_fork_steps.lock().unwrap().push(fork_step);

                let script = match fork_step {
                    // Seed 0: has a generic step at step 1 (T0+T1 active) and a sketch site at step 3 (fork_step 2)
                    None => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"app.py:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"STEP","op":"line","loc":"app.py:2","res":"","detail":""}
{"step":3,"t":30,"tid":"T0","kind":"SYNC_ACQUIRE","op":"acquire","loc":"app.py:42","res":"SKETCH_LOCK","detail":""}
{"step":4,"t":40,"tid":"T1","kind":"THREAD_START","op":"start","loc":"app.py:5","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":40,"failure":null}
EOF
exit 0
"#,
                    // Fork at step 2 (the sketch-matched site): keeps prefix 0..=2 identical,
                    // then adds SYNC_RELEASE at step 4 (same thread T0 -> NO novel causal edge,
                    // yet improves sketch_score so it is admitted to corpus!).
                    Some(2) => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"app.py:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"STEP","op":"line","loc":"app.py:2","res":"","detail":""}
{"step":3,"t":30,"tid":"T0","kind":"SYNC_ACQUIRE","op":"acquire","loc":"app.py:42","res":"SKETCH_LOCK","detail":""}
{"step":4,"t":40,"tid":"T0","kind":"SYNC_RELEASE","op":"release","loc":"app.py:43","res":"SKETCH_LOCK","detail":"sketch_stage"}
{"step":5,"t":50,"tid":"T1","kind":"THREAD_START","op":"start","loc":"app.py:5","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":5,"virtualTimeNs":50,"failure":null}
EOF
exit 0
"#,
                    // Fork at step 3 (from the sketch-improved corpus entry) reproduces the failure!
                    Some(3) => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"app.py:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"STEP","op":"line","loc":"app.py:2","res":"","detail":""}
{"step":3,"t":30,"tid":"T0","kind":"SYNC_ACQUIRE","op":"acquire","loc":"app.py:42","res":"SKETCH_LOCK","detail":""}
{"step":4,"t":40,"tid":"T0","kind":"SYNC_RELEASE","op":"release","loc":"app.py:43","res":"SKETCH_LOCK","detail":"sketch_stage"}
{"step":5,"t":50,"tid":"T1","kind":"THREAD_START","op":"start","loc":"app.py:5","res":"","detail":""}
{"step":6,"t":60,"tid":"T1","kind":"SYNC_ACQUIRE","op":"acquire","loc":"app.py:80","res":"SKETCH_LOCK","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":6,"virtualTimeNs":60,"failure":{"kind":"assertion","message":"sketch guided hit","step":6,"thread":"T1","location":null,"deadlock":null,"divergence":null}}
EOF
exit 1
"#,
                    Some(_) => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"app.py:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"THREAD_START","op":"start","loc":"app.py:5","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":20,"failure":null}
EOF
exit 0
"#,
                };

                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let store = RunStore::new(dir.path().join("runs"));
        let adapter = SketchMockAdapter {
            seen_conflicts: Arc::new(Mutex::new(Vec::new())),
            seen_fork_steps: Arc::new(Mutex::new(Vec::new())),
        };
        let cfg = GuidedConfig {
            sync_sketch: None,
            sketch_path: Some(sketch_path),
            sketch_window: 20,
            ..Default::default()
        };
        let rep = execute_guided_check_with_config(&store, &adapter, &base_req(0), 4, 1, &cfg)
            .unwrap();

        let conflicts = adapter.seen_conflicts.lock().unwrap();
        // Seed 0 conflict_sites seeded with sketch.near_failure_sites in sorted order
        let mut expected_sites = sketch.near_failure_sites(20);
        expected_sites.sort();
        for site in &expected_sites {
            assert!(
                conflicts[0].contains(site),
                "seed 0 missing sketch site {site} in {:?}",
                conflicts[0]
            );
        }
        let mut sorted_seed0_conflicts = conflicts[0].clone();
        sorted_seed0_conflicts.sort();
        assert_eq!(conflicts[0], sorted_seed0_conflicts);

        // First fork step chosen from seed 0 must be step 2 (the sketch-matched site at step 3 - 1)
        let forks = adapter.seen_fork_steps.lock().unwrap();
        assert_eq!(forks[1], Some(2));
        assert!(rep.failed >= 1);
        assert!(rep.corpus_size >= 2);
    }

    #[test]
    fn corpus_entry_priority_score_weights_sketch_score() {
        let low = CorpusEntry {
            run_id: "r1".to_string(),
            run_dir: PathBuf::from("/tmp/r1"),
            novel_edges: 2,
            sketch_score: 0,
            fork_steps: vec![1, 2],
            conflict_sites: vec![],
            cursor: 0,
            seq_id: 0,
        };
        let high = CorpusEntry {
            run_id: "r2".to_string(),
            run_dir: PathBuf::from("/tmp/r2"),
            novel_edges: 0,
            sketch_score: 3,
            fork_steps: vec![1, 2],
            conflict_sites: vec![],
            cursor: 0,
            seq_id: 1,
        };
        assert_eq!(low.priority_score(), 2);
        assert_eq!(high.priority_score(), 6);
        assert!(high > low);
    }

    #[test]
    fn guided_early_stops_immediately_on_seed0_signature_match_and_skips_unmatched_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct SigEarlyStopAdapter {
            calls: Arc<AtomicUsize>,
            seed0_only_match: bool,
        }

        impl WorkerAdapter for SigEarlyStopAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let idx = self.calls.fetch_add(1, Ordering::SeqCst);
                let (status, exit_code, msg_opt) = if self.seed0_only_match {
                    ("fail", 1, Some("AssertionError: target failure"))
                } else {
                    match idx {
                        0 => ("fail", 1, Some("AssertionError: unrelated error")),
                        1 => ("pass", 0, None),
                        2 => ("fail", 1, Some("AssertionError: target failure")),
                        _ => ("pass", 0, None),
                    }
                };
                let failure_json = match msg_opt {
                    Some(msg) => format!(
                        r#"{{"kind":"assertion","message":"{msg}","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}"#
                    ),
                    None => "null".to_string(),
                };
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"idx={idx}"}}
{{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"s.py:1","res":"","detail":""}}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"{status}","exitCode":{exit_code},"steps":1,"virtualTimeNs":10,"failure":{failure_json}}}
EOF
exit {exit_code}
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
        let sig = crate::schema::ExpectedSignature::from_exprs(&["assert:target failure".into()]);

        // Case A: Seed 0 fails matching signature -> instant early stop with 1 schedule.
        let adapter_a = SigEarlyStopAdapter {
            calls: Arc::new(AtomicUsize::new(0)),
            seed0_only_match: true,
        };
        let mut cfg_a = GuidedConfig::default().with_early_stop(Some(sig.clone()));
        cfg_a.jobs = Some(3);
        let rep_a =
            execute_guided_check_with_config(&store, &adapter_a, &base_req(0), 10, 1, &cfg_a)
                .unwrap();
        assert_eq!(rep_a.total_schedules, 1);
        assert_eq!(rep_a.failed, 1);

        // Case B: Seed 0 fails with unrelated error -> continues; Seed 2 matches -> stops <= 3.
        let adapter_b = SigEarlyStopAdapter {
            calls: Arc::new(AtomicUsize::new(0)),
            seed0_only_match: false,
        };
        let mut cfg_b = GuidedConfig::default().with_early_stop(Some(sig));
        cfg_b.jobs = Some(2);
        let rep_b =
            execute_guided_check_with_config(&store, &adapter_b, &base_req(50), 10, 1, &cfg_b)
                .unwrap();
        assert!(
            (2..=3).contains(&rep_b.total_schedules),
            "expected Seed 0 to continue and Seed 2 to stop early, got {} schedules",
            rep_b.total_schedules
        );
        assert_eq!(rep_b.failed, 2);
    }

    #[test]
    fn guided_runs_parallel_probes_concurrently_when_jobs_gt_1() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        struct ConcurrentMockAdapter {
            calls: Arc<AtomicUsize>,
            in_flight: Arc<AtomicUsize>,
            peak_in_flight: Arc<AtomicUsize>,
        }

        impl WorkerAdapter for ConcurrentMockAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let call_idx = self.calls.fetch_add(1, Ordering::SeqCst);
                if call_idx >= 1 {
                    let active = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    self.peak_in_flight.fetch_max(active, Ordering::SeqCst);
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while self.peak_in_flight.load(Ordering::SeqCst) < 2
                        && Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    self.in_flight.fetch_sub(1, Ordering::SeqCst);
                }
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":10,"tid":"T0","kind":"THREAD_CREATE","op":"spawn","loc":"p.py:1","res":"T1","detail":""}
{"step":2,"t":20,"tid":"T1","kind":"THREAD_START","op":"start","loc":"p.py:5","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":20,"failure":null}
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
        let adapter = ConcurrentMockAdapter {
            calls: Arc::new(AtomicUsize::new(0)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            peak_in_flight: Arc::new(AtomicUsize::new(0)),
        };
        let cfg = GuidedConfig {
            jobs: Some(3),
            ..Default::default()
        };
        let rep =
            execute_guided_check_with_config(&store, &adapter, &base_req(0), 7, 1, &cfg).unwrap();

        assert_eq!(rep.total_schedules, 7);
        assert_eq!(rep.passed, 7);
        assert!(
            adapter.peak_in_flight.load(Ordering::SeqCst) >= 2,
            "expected concurrent execution with jobs=3, peak={}",
            adapter.peak_in_flight.load(Ordering::SeqCst)
        );
    }
}
