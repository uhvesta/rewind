//! Coverage-guided schedule exploration driven by happens-before causal edges.

use crate::prng::derive_seed;
use crate::runner::{
    execute_single_run, extract_conflict_sites, RunMode, RunRequest, WorkerAdapter,
};
use crate::schema::{CanonicalEvent, EventKind, RunRecord, StrategyKind};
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

/// Summary of coverage-guided schedule exploration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuidedReport {
    pub total_schedules: usize,
    pub passed: usize,
    pub failed: usize,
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

fn prioritized_fork_steps(events: &[CanonicalEvent], novel_sites: &BTreeSet<String>) -> Vec<u64> {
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
        self.novel_edges.saturating_sub(round)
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
    if num_seeds == 0 {
        return Ok(GuidedReport {
            total_schedules: 0,
            passed: 0,
            failed: 0,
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

    let mut global_edges: BTreeSet<CausalEdge> = BTreeSet::new();
    let mut heap: BinaryHeap<CorpusEntry> = BinaryHeap::new();
    let mut records: Vec<RunRecord> = Vec::new();
    let mut corpus_size = 0usize;
    let mut next_seq_id = 0usize;

    // Seed 0 establishes the initial trace and edge corpus.
    let mut seed0_req = template_req.clone();
    seed0_req.pass_fast = false;
    seed0_req.no_cache = true;
    let seed0_rec = execute_single_run(store, adapter, &seed0_req)?;
    let (seed0_dir_opt, seed0_events) = load_events(store, &seed0_rec.run_id);
    records.push(seed0_rec.clone());

    let seed0_edges = extract_causal_edges(&seed0_events);
    let seed0_novel: Vec<CausalEdge> = seed0_edges.difference(&global_edges).cloned().collect();
    for edge in &seed0_novel {
        global_edges.insert(edge.clone());
    }

    if let Some(seed0_dir) = seed0_dir_opt {
        let novel_sites = collect_edge_sites(&seed0_novel);
        let fork_steps = prioritized_fork_steps(&seed0_events, &novel_sites);
        let mut conflict_sites: BTreeSet<String> = novel_sites;
        conflict_sites.extend(extract_conflict_sites(&seed0_events));

        corpus_size += 1;
        let entry = CorpusEntry {
            run_id: seed0_rec.run_id,
            run_dir: seed0_dir,
            novel_edges: seed0_novel.len().max(1),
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

    while (records.len() as u64) < num_seeds {
        let step_idx = records.len();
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
            fallback_req.conflict_sites = collect_edge_sites(&global_edges).into_iter().collect();
            fallback_req.pass_fast = false;
            fallback_req.no_cache = true;
            fallback_req
        };

        let child_rec = execute_single_run(store, adapter, &req)?;
        let (child_dir_opt, child_events) = load_events(store, &child_rec.run_id);
        records.push(child_rec.clone());

        let child_edges = extract_causal_edges(&child_events);
        let novel: Vec<CausalEdge> = child_edges.difference(&global_edges).cloned().collect();
        if !novel.is_empty() {
            for edge in &novel {
                global_edges.insert(edge.clone());
            }
            if let Some(child_dir) = child_dir_opt {
                let novel_sites = collect_edge_sites(&novel);
                let fork_steps = prioritized_fork_steps(&child_events, &novel_sites);
                let mut conflict_sites = novel_sites;
                conflict_sites.extend(extract_conflict_sites(&child_events));

                corpus_size += 1;
                let entry = CorpusEntry {
                    run_id: child_rec.run_id,
                    run_dir: child_dir,
                    novel_edges: novel.len(),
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

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut retained_passing = Vec::new();
    let mut failed_runs = Vec::new();

    for rec in &records {
        if rec.status.is_pass() {
            passed += 1;
            if retained_passing.len() < keep_passing {
                retained_passing.push(rec.clone());
            } else {
                let _ = store.delete_run(&rec.run_id);
            }
        } else {
            failed += 1;
            failed_runs.push(rec.clone());
        }
    }

    let (read_from_edges, lock_order_edges, sync_handoff_edges) = count_edge_kinds(&global_edges);

    Ok(GuidedReport {
        total_schedules: records.len(),
        passed,
        failed,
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
        // Retained passing (1) + failed runs are kept in store; extra passing runs deleted.
        let listed = store.list_runs(None, None, 100).unwrap();
        assert_eq!(listed.len(), 1 + rep.failed_runs.len());
    }
}
