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
use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;

const PROBE_STRATEGIES: &[StrategyKind] = &[
    StrategyKind::Starve,
    StrategyKind::Wakeup,
    StrategyKind::Conflict,
    StrategyKind::Pct,
];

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

/// Count non-exit/non-blocking context switches across threads.
///
/// Inspects consecutive thread-execution `events` (ignoring `RunStart`, `RunEnd`, and
/// empty-`tid` meta events) and counts transitions where `tid` changes and the previous
/// event is not `ThreadEnd`, `SyncBlock`, `Sleep`, or `Timeout`. Falls back to `schedule`
/// steps when fewer than two thread-execution events are available.
pub fn count_preemptions(events: &[CanonicalEvent], schedule: Option<&Schedule>) -> u32 {
    let exec_events: Vec<&CanonicalEvent> = events
        .iter()
        .filter(|ev| {
            !ev.tid.is_empty() && !matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd)
        })
        .collect();

    if exec_events.len() >= 2 {
        let mut count = 0u32;
        for w in exec_events.windows(2) {
            let prev = w[0];
            let curr = w[1];
            if prev.tid != curr.tid
                && !matches!(
                    prev.kind,
                    EventKind::ThreadEnd
                        | EventKind::SyncBlock
                        | EventKind::Sleep
                        | EventKind::Timeout
                )
            {
                count = count.saturating_add(1);
            }
        }
        return count;
    }

    if let Some(sched) = schedule {
        if sched.steps.len() >= 2 {
            let mut count = 0u32;
            for w in sched.steps.windows(2) {
                if w[0].thread_id != w[1].thread_id && w[0].kind != DecisionKind::ThreadExit {
                    count = count.saturating_add(1);
                }
            }
            return count;
        }
    }

    0
}

fn count_preemptions_up_to(events: &[CanonicalEvent], max_step: u64) -> u32 {
    let prefix: Vec<CanonicalEvent> = events
        .iter()
        .filter(|ev| ev.step <= max_step)
        .cloned()
        .collect();
    count_preemptions(&prefix, None)
}

fn prefix_hash(events: &[CanonicalEvent], max_step: u64) -> String {
    let mut hasher = Sha256::new();
    for ev in events.iter().filter(|ev| ev.step >= 1 && ev.step <= max_step) {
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
    hex::encode(hasher.finalize())
}

fn next_tid_after(events: &[CanonicalEvent], fork_step: u64) -> String {
    events
        .iter()
        .find(|ev| {
            ev.step > fork_step
                && !ev.tid.is_empty()
                && !matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd)
        })
        .map(|ev| ev.tid.clone())
        .unwrap_or_default()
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
            // (b) Never prune if another thread has a conflicting access on `ev.res`.
            if other.res == ev.res {
                match ev.kind {
                    EventKind::MemWrite => return false,
                    EventKind::MemRead => {
                        if other.kind == EventKind::MemWrite || is_sync_kind(other.kind) {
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

/// Hash the dependence order in expected linear time. A thread's program
/// order, the write generation seen by each access and a global barrier
/// generation uniquely label the events. Independent events can therefore
/// be accumulated in any order without building pairwise edges.
pub fn canonical_trace_digest(events: &[CanonicalEvent]) -> String {
    use std::collections::HashMap;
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

struct ProbeTask {
    fork_step: u64,
    prefix_digest: String,
    req: RunRequest,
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
) -> Result<Vec<(u64, String, RunRecord)>> {
    let run_one = |task: ProbeTask| -> Result<(u64, String, RunRecord)> {
        let rec = execute_single_run(store, adapter, &task.req)?;
        Ok((task.fork_step, task.prefix_digest, rec))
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
            coverage_gaps: Vec::new(),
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

    let mut records = vec![root_rec.clone()];
    let mut visited_event_hashes: BTreeSet<String> = BTreeSet::new();
    visited_event_hashes.insert(root_rec.event_hash.clone());
    let mut visited_canonical_traces: BTreeSet<String> = BTreeSet::new();
    if !root_events.is_empty() {
        visited_canonical_traces.insert(canonical_trace_digest(&root_events));
    }
    let mut visited_branch_keys: BTreeSet<(String, u64, String)> = BTreeSet::new();
    let mut probed_prefix_forks: BTreeSet<(String, u64)> = BTreeSet::new();
    let mut uncovered = BTreeSet::new();
    let mut complete = !root_events.is_empty() && root_dir_opt.is_some();
    let mut coverage_gaps: Vec<String> = Vec::new();

    let mut bfs_queue: VecDeque<(RunRecord, PathBuf, Vec<CanonicalEvent>)> = VecDeque::new();
    let root_preemptions = count_preemptions(&root_events, root_sched.as_ref());
    let root_outcome = classify_outcome(&root_rec);
    if root_preemptions > cfg.max_preemptions {
        complete = false;
        pruned_preemption_bound += 1;
    } else if !matches!(
        root_outcome,
        OutcomeClass::HarnessError
            | OutcomeClass::EnvironmentFailure
            | OutcomeClass::TargetNotReached
    ) {
        if let Some(root_dir) = root_dir_opt {
            bfs_queue.push_back((root_rec, root_dir, root_events));
        }
    }

    let probes_per_step = cfg.branch_probe_seeds.max(1);

    'bfs: while let Some((parent_rec, parent_dir, parent_events)) = bfs_queue.pop_front() {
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
        let mut choices = std::collections::BTreeMap::<u64, BTreeSet<u32>>::new();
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
        'choices: for (step, alternatives) in choices {
            let fork_step = step.saturating_sub(1);
            let prefix_digest = prefix_hash(&parent_events, fork_step);
            let preemptions = count_preemptions_up_to(&parent_events, fork_step);
            if preemptions > cfg.max_preemptions {
                pruned_preemption_bound += 1;
                continue;
            }
            if !recorded && is_step_provably_independent(&parent_events, step) {
                pruned_equivalent += 1;
                pruned_equivalent_schedules += 1;
                continue;
            }

            let parent_next = next_tid_after(&parent_events, fork_step);
            let parent_next = crate::prove::parse_tid_str(&parent_next)
                .map(|tid| format!("T{tid}"))
                .unwrap_or(parent_next);
            let key = |tid| (prefix_digest.clone(), fork_step, tid);
            visited_branch_keys.insert(key(parent_next));
            let alternatives_unknown = alternatives.is_empty();
            let mut probes = Vec::new();
            for tid in alternatives {
                // A switch away from a still-runnable thread consumes one
                // preemption. Blocked or finished threads yield for free.
                if recorded && preemptions == cfg.max_preemptions
                    && parent_events.iter().rev().find(|e| e.step <= fork_step && e.step > 0
                        && !e.tid.is_empty()).is_some_and(|prev| {
                            crate::prove::parse_tid_str(&prev.tid).is_some_and(|id| id != tid)
                                && !matches!(prev.kind, EventKind::ThreadEnd | EventKind::SyncBlock
                                    | EventKind::Sleep | EventKind::Timeout)
                        })
                {
                    pruned_preemption_bound += 1;
                    continue;
                }
                let branch = key(format!("T{tid}"));
                if !visited_branch_keys.insert(branch.clone()) {
                    pruned_equivalent += 1;
                    continue;
                }
                uncovered.insert(branch);
                probes.push(Some(tid));
            }
            if !recorded && (alternatives_unknown || !probes.is_empty()) {
                if !probed_prefix_forks.insert((prefix_digest.clone(), fork_step)) {
                    pruned_equivalent += 1;
                    continue;
                }
                probes.resize(probes.len().max(probes_per_step as usize), None);
            }
            for (probe_idx, forced_tid) in probes.into_iter().enumerate() {
                // Stop building requests (and hashing further prefixes) once the run budget
                // is spent; the unbuilt probe means coverage is not exhaustive.
                if pending_tasks.len() >= remaining_budget {
                    budget_exhausted = true;
                    break 'choices;
                }
                let strategy = PROBE_STRATEGIES[(probe_idx as usize) % PROBE_STRATEGIES.len()];
                let seed = derive_seed(template_req.seed, fork_step, probe_idx as usize);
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
                    req,
                });
            }
        }

        if pending_tasks.is_empty() {
            if budget_exhausted {
                break 'bfs;
            }
            continue;
        }

        let results = execute_probe_batch(store, adapter, pending_tasks, cfg.jobs)?;
        explored += results.len();

        for (fork_step, prefix_digest, child_rec) in results {
            let (child_dir_opt, child_events, child_sched) =
                load_run_artifacts(store, &child_rec.run_id);
            let chosen_next_tid = next_tid_after(&child_events, fork_step);
            if child_events.is_empty() || child_dir_opt.is_none() {
                complete = false;
            }
            let chosen_next_tid = crate::prove::parse_tid_str(&chosen_next_tid)
                .map(|tid| format!("T{tid}"))
                .unwrap_or(chosen_next_tid);
            let branch = (prefix_digest, fork_step, chosen_next_tid);
            visited_branch_keys.insert(branch.clone());

            let child_preemptions = count_preemptions(&child_events, child_sched.as_ref());
            records.push(child_rec.clone());

            if child_preemptions > cfg.max_preemptions {
                pruned_preemption_bound += 1;
                continue;
            }

            uncovered.remove(&branch);
            if !visited_event_hashes.insert(child_rec.event_hash.clone()) {
                pruned_equivalent += 1;
                continue;
            }
            if !child_events.is_empty()
                && !visited_canonical_traces.insert(canonical_trace_digest(&child_events))
            {
                pruned_equivalent += 1;
                pruned_equivalent_schedules += 1;
                // Equivalent interleavings can have different remaining budgets.
                // Still account for recorded choices on this distinct prefix.
                if !child_dir_opt
                    .as_ref()
                    .is_some_and(|d| d.join("branch_points.json").is_file())
                {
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
                    bfs_queue.push_back((child_rec, child_dir, child_events));
                }
            }
        }

        if budget_exhausted {
            break 'bfs;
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
}
