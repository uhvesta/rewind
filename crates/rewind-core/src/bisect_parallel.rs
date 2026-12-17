use crate::schema::OutcomeClass;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(test)]
use std::sync::Barrier;
use std::sync::{Condvar, Mutex};

/// Configuration for parallel-collision delta-debugging.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectParallelConfig {
    /// Maximum number of worker threads used to execute a candidate subset concurrently.
    pub jobs: usize,
    /// Maximum number of uncached subset evaluations permitted during bisection.
    pub max_runs: usize,
}

impl Default for BisectParallelConfig {
    fn default() -> Self {
        Self {
            jobs: 2,
            max_runs: 100,
        }
    }
}

/// Outcome of executing a single test within a candidate parallel subset.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectParallelSingleOutcome {
    pub test: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_class: Option<OutcomeClass>,
    pub run_id: Option<String>,
    pub failure_message: Option<String>,
}

impl BisectParallelSingleOutcome {
    /// Return the effective [`OutcomeClass`], falling back to `TargetPass`/`TargetFailure`
    /// derived from `passed` when `outcome_class` is `None`.
    pub fn effective_outcome_class(&self) -> OutcomeClass {
        self.outcome_class.unwrap_or(if self.passed {
            OutcomeClass::TargetPass
        } else {
            OutcomeClass::TargetFailure
        })
    }

    /// Returns `true` when this probe is invalid (infrastructure, harness, instrumentation,
    /// target-not-reached, or step-budget exhaustion).
    pub fn is_invalid_probe(&self) -> bool {
        !self.effective_outcome_class().is_valid_run()
    }

    /// Returns `true` iff this probe represents a valid `TargetPass`.
    pub fn is_valid_pass(&self) -> bool {
        self.effective_outcome_class() == OutcomeClass::TargetPass
    }
}

/// Aggregated outcome of executing a candidate subset of tests concurrently.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectParallelSubsetOutcome {
    pub passed: bool,
    pub outcomes: Vec<BisectParallelSingleOutcome>,
    pub failing_run_ids: Vec<String>,
    pub failure_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_outcome_class: Option<OutcomeClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_run_id: Option<String>,
}

impl BisectParallelSubsetOutcome {
    /// Returns `true` when this subset evaluation observed an invalid probe outcome.
    pub fn is_invalid_probe(&self) -> bool {
        self.invalid_outcome_class.is_some()
    }
}

/// Single step recorded in the parallel bisection evaluation history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectParallelTraceEntry {
    pub step: usize,
    pub tests: Vec<String>,
    pub passed: bool,
    pub cached: bool,
    pub failing_run_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_outcome_class: Option<OutcomeClass>,
}

/// Final delta-debugging report identifying a minimal concurrent-colliding test subset.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectParallelReport {
    /// `"found_pair" | "found_minimal_set" | "standalone_failure" | "all_passed" | "budget_exhausted" | "inconclusive"`
    pub status: String,
    pub jobs: usize,
    pub initial_tests: Vec<String>,
    pub minimal_set: Vec<String>,
    pub colliding_pair: Option<(String, String)>,
    pub runs_executed: usize,
    pub cache_hits: usize,
    pub truncated_by_budget: bool,
    pub failing_run_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_outcome_class: Option<OutcomeClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_run_id: Option<String>,
    pub failure_message: Option<String>,
    pub history: Vec<BisectParallelTraceEntry>,
}

fn aggregate_subset_outcome(
    outcomes: Vec<BisectParallelSingleOutcome>,
) -> BisectParallelSubsetOutcome {
    if let Some(first_invalid) = outcomes.iter().find(|o| o.is_invalid_probe()) {
        let invalid_outcome_class = Some(first_invalid.effective_outcome_class());
        let invalid_run_id = first_invalid.run_id.clone();
        let failure_message = first_invalid.failure_message.clone();
        let failing_run_ids = invalid_run_id.iter().cloned().collect();
        return BisectParallelSubsetOutcome {
            passed: false,
            outcomes,
            failing_run_ids,
            failure_message,
            invalid_outcome_class,
            invalid_run_id,
        };
    }

    let passed = outcomes.iter().all(|o| o.is_valid_pass());
    let mut failing_run_ids = Vec::new();
    let mut failure_message = None;
    for o in &outcomes {
        if !o.is_valid_pass() {
            if let Some(ref run_id) = o.run_id {
                failing_run_ids.push(run_id.clone());
            }
            if failure_message.is_none() {
                failure_message = o.failure_message.clone();
            }
        }
    }
    BisectParallelSubsetOutcome {
        passed,
        outcomes,
        failing_run_ids,
        failure_message,
        invalid_outcome_class: None,
        invalid_run_id: None,
    }
}

struct StartupGateState {
    expected: usize,
    ready: usize,
    open: bool,
    aborted: bool,
}

struct StartupGate {
    state: Mutex<StartupGateState>,
    cvar: Condvar,
}

impl StartupGate {
    fn new(expected: usize) -> Self {
        Self {
            state: Mutex::new(StartupGateState {
                expected,
                ready: 0,
                open: false,
                aborted: false,
            }),
            cvar: Condvar::new(),
        }
    }

    fn wait_or_abort(&self) -> bool {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.ready += 1;
        if !guard.aborted && guard.ready >= guard.expected {
            guard.open = true;
            self.cvar.notify_all();
            return true;
        }
        while !guard.open && !guard.aborted {
            guard = match self.cvar.wait(guard) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        guard.open && !guard.aborted
    }

    fn abort(&self) {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.aborted = true;
        self.cvar.notify_all();
    }
}

/// Execute `subset` using up to `jobs` concurrent worker threads, synchronizing worker startup
/// with a cancellable startup gate so concurrent tests genuinely overlap in execution and partial
/// thread-creation failures never deadlock already-spawned workers.
pub fn run_subset_concurrently<F>(
    subset: &[String],
    jobs: usize,
    run_one: F,
) -> Result<BisectParallelSubsetOutcome>
where
    F: Fn(&str) -> Result<BisectParallelSingleOutcome> + Sync,
{
    run_subset_concurrently_impl(subset, jobs, run_one, &|_| Ok(()))
}

fn run_subset_concurrently_impl<F>(
    subset: &[String],
    jobs: usize,
    run_one: F,
    before_spawn: &(dyn Fn(usize) -> std::io::Result<()> + Sync),
) -> Result<BisectParallelSubsetOutcome>
where
    F: Fn(&str) -> Result<BisectParallelSingleOutcome> + Sync,
{
    if jobs == 0 {
        bail!("run_subset_concurrently requires jobs >= 1");
    }

    if subset.is_empty() {
        return Ok(BisectParallelSubsetOutcome {
            passed: true,
            outcomes: Vec::new(),
            failing_run_ids: Vec::new(),
            failure_message: None,
            invalid_outcome_class: None,
            invalid_run_id: None,
        });
    }

    if subset.len() == 1 || jobs == 1 {
        let mut outcomes = Vec::with_capacity(subset.len());
        for test in subset {
            outcomes.push(run_one(test)?);
        }
        return Ok(aggregate_subset_outcome(outcomes));
    }

    let worker_count = jobs.min(subset.len());
    let gate = StartupGate::new(worker_count);
    // Start work-stealing cursor after each worker's dedicated initial index (`0..worker_count`)
    // so a fast worker never runs both `subset[0]` and `subset[1]` sequentially before a peer
    // wakes up from the startup gate.
    let cursor = AtomicUsize::new(worker_count);
    let slots: Mutex<Vec<Option<Result<BisectParallelSingleOutcome>>>> =
        Mutex::new((0..subset.len()).map(|_| None).collect());

    let spawn_res: Result<()> = std::thread::scope(|scope| {
        for worker_id in 0..worker_count {
            if let Err(err) = before_spawn(worker_id) {
                gate.abort();
                return Err(anyhow!(
                    "failed to spawn parallel bisect worker {worker_id}: {err}"
                ));
            }
            let gate_ref = &gate;
            let cursor_ref = &cursor;
            let slots_ref = &slots;
            let run_one_ref = &run_one;
            let spawned = std::thread::Builder::new()
                .name(format!("rewind-bisect-{worker_id}"))
                .spawn_scoped(scope, move || {
                    if !gate_ref.wait_or_abort() {
                        return;
                    }
                    let mut next_idx = worker_id;
                    loop {
                        if next_idx >= subset.len() {
                            break;
                        }
                        let outcome = run_one_ref(&subset[next_idx]);
                        if let Ok(mut guard) = slots_ref.lock() {
                            guard[next_idx] = Some(outcome);
                        }
                        next_idx = cursor_ref.fetch_add(1, Ordering::Relaxed);
                    }
                });
            if let Err(err) = spawned {
                gate.abort();
                return Err(anyhow!(
                    "failed to spawn parallel bisect worker {worker_id}: {err}"
                ));
            }
        }
        Ok(())
    });
    spawn_res?;

    let mut guard = slots
        .into_inner()
        .map_err(|_| anyhow!("parallel subset worker mutex poisoned"))?;
    let mut outcomes = Vec::with_capacity(subset.len());
    for (idx, slot) in guard.iter_mut().enumerate() {
        let res = slot
            .take()
            .ok_or_else(|| anyhow!("missing outcome for subset index {idx}"))?;
        outcomes.push(res?);
    }

    Ok(aggregate_subset_outcome(outcomes))
}

enum EvalResult {
    Outcome(BisectParallelSubsetOutcome),
    InvalidProbe(BisectParallelSubsetOutcome),
    BudgetExhausted,
}

struct Evaluator<F> {
    runner: F,
    max_runs: usize,
    runs_executed: usize,
    cache_hits: usize,
    cache: HashMap<Vec<String>, BisectParallelSubsetOutcome>,
    history: Vec<BisectParallelTraceEntry>,
}

impl<F> Evaluator<F>
where
    F: FnMut(&[String]) -> Result<BisectParallelSubsetOutcome>,
{
    fn new(runner: F, max_runs: usize) -> Self {
        Self {
            runner,
            max_runs,
            runs_executed: 0,
            cache_hits: 0,
            cache: HashMap::new(),
            history: Vec::new(),
        }
    }

    fn eval(&mut self, subset: &[String]) -> Result<EvalResult> {
        let mut key = subset.to_vec();
        key.sort();

        if let Some(cached) = self.cache.get(&key) {
            self.cache_hits += 1;
            self.history.push(BisectParallelTraceEntry {
                step: self.history.len() + 1,
                tests: subset.to_vec(),
                passed: cached.passed,
                cached: true,
                failing_run_ids: cached.failing_run_ids.clone(),
                invalid_outcome_class: cached.invalid_outcome_class,
            });
            return Ok(EvalResult::Outcome(cached.clone()));
        }

        if self.runs_executed >= self.max_runs {
            return Ok(EvalResult::BudgetExhausted);
        }

        self.runs_executed += 1;
        let outcome = (self.runner)(subset)?;
        self.history.push(BisectParallelTraceEntry {
            step: self.history.len() + 1,
            tests: subset.to_vec(),
            passed: outcome.passed && !outcome.is_invalid_probe(),
            cached: false,
            failing_run_ids: outcome.failing_run_ids.clone(),
            invalid_outcome_class: outcome.invalid_outcome_class,
        });

        if outcome.is_invalid_probe() {
            if self.runs_executed < self.max_runs {
                self.runs_executed += 1;
                let retry = (self.runner)(subset)?;
                self.history.push(BisectParallelTraceEntry {
                    step: self.history.len() + 1,
                    tests: subset.to_vec(),
                    passed: retry.passed && !retry.is_invalid_probe(),
                    cached: false,
                    failing_run_ids: retry.failing_run_ids.clone(),
                    invalid_outcome_class: retry.invalid_outcome_class,
                });
                if !retry.is_invalid_probe() {
                    self.cache.insert(key, retry.clone());
                    return Ok(EvalResult::Outcome(retry));
                }
                return Ok(EvalResult::InvalidProbe(retry));
            }
            return Ok(EvalResult::InvalidProbe(outcome));
        }

        self.cache.insert(key, outcome.clone());
        Ok(EvalResult::Outcome(outcome))
    }

    fn build_report(
        self,
        status: &str,
        jobs: usize,
        initial_tests: Vec<String>,
        minimal_set: Vec<String>,
        colliding_pair: Option<(String, String)>,
        truncated_by_budget: bool,
        failing_run_ids: Vec<String>,
        failure_message: Option<String>,
    ) -> BisectParallelReport {
        BisectParallelReport {
            status: status.to_string(),
            jobs,
            initial_tests,
            minimal_set,
            colliding_pair,
            runs_executed: self.runs_executed,
            cache_hits: self.cache_hits,
            truncated_by_budget,
            failing_run_ids,
            invalid_outcome_class: None,
            invalid_run_id: None,
            failure_message,
            history: self.history,
        }
    }

    fn build_inconclusive_report(
        self,
        jobs: usize,
        initial_tests: Vec<String>,
        invalid: BisectParallelSubsetOutcome,
    ) -> BisectParallelReport {
        let invalid_outcome_class = invalid.invalid_outcome_class;
        let cls_str = invalid_outcome_class
            .map(|c| c.as_str())
            .unwrap_or("unknown_invalid_outcome");
        let invalid_run_id = invalid
            .invalid_run_id
            .or_else(|| invalid.failing_run_ids.first().cloned());
        let rid_display = invalid_run_id.as_deref().unwrap_or("none");
        let detail = invalid
            .failure_message
            .as_deref()
            .filter(|m| !m.is_empty())
            .map(|m| format!(": {m}"))
            .unwrap_or_default();
        let failure_message = Some(format!(
            "inconclusive: probe returned invalid outcome '{}' (run_id={}{})",
            cls_str, rid_display, detail
        ));
        BisectParallelReport {
            status: "inconclusive".to_string(),
            jobs,
            initial_tests,
            minimal_set: Vec::new(),
            colliding_pair: None,
            runs_executed: self.runs_executed,
            cache_hits: self.cache_hits,
            truncated_by_budget: false,
            failing_run_ids: Vec::new(),
            invalid_outcome_class,
            invalid_run_id,
            failure_message,
            history: self.history,
        }
    }
}

/// Minimize a failing concurrent test set into a minimal colliding subset using Zeller &
/// Hildebrandt's `ddmin` delta-debugging algorithm with a custom subset evaluator.
pub fn bisect_parallel_subsets<F>(
    tests: &[String],
    cfg: &BisectParallelConfig,
    eval_subset: F,
) -> Result<BisectParallelReport>
where
    F: FnMut(&[String]) -> Result<BisectParallelSubsetOutcome>,
{
    if tests.is_empty() {
        bail!("bisect_parallel_subsets requires at least one test");
    }
    if cfg.jobs == 0 {
        bail!("bisect_parallel_subsets requires jobs >= 1");
    }
    if cfg.max_runs == 0 {
        bail!("bisect_parallel_subsets requires max_runs >= 1");
    }

    let initial_tests = tests.to_vec();
    let mut eval = Evaluator::new(eval_subset, cfg.max_runs);

    let full_out = match eval.eval(&initial_tests)? {
        EvalResult::BudgetExhausted => {
            return Ok(eval.build_report(
                "budget_exhausted",
                cfg.jobs,
                initial_tests,
                Vec::new(),
                None,
                true,
                Vec::new(),
                None,
            ));
        }
        EvalResult::InvalidProbe(bad) => {
            return Ok(eval.build_inconclusive_report(cfg.jobs, initial_tests, bad));
        }
        EvalResult::Outcome(out) => out,
    };

    if full_out.passed {
        return Ok(eval.build_report(
            "all_passed",
            cfg.jobs,
            initial_tests,
            Vec::new(),
            None,
            false,
            Vec::new(),
            None,
        ));
    }

    if tests.len() == 1 {
        return Ok(eval.build_report(
            "standalone_failure",
            cfg.jobs,
            initial_tests.clone(),
            initial_tests,
            None,
            false,
            full_out.failing_run_ids,
            full_out.failure_message,
        ));
    }

    let mut best = initial_tests.clone();
    let mut best_failing_run_ids = full_out.failing_run_ids;
    let mut best_failure_message = full_out.failure_message;
    let mut n = 2usize;
    let mut truncated = false;

    'outer: while best.len() >= 2 {
        let len = best.len();
        let n_eff = n.min(len);

        for i in 0..n_eff {
            let start = (i * len) / n_eff;
            let end = ((i + 1) * len) / n_eff;
            let chunk = &best[start..end];
            match eval.eval(chunk)? {
                EvalResult::BudgetExhausted => {
                    truncated = true;
                    break 'outer;
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(cfg.jobs, initial_tests, bad));
                }
                EvalResult::Outcome(out) if !out.passed => {
                    best = chunk.to_vec();
                    best_failing_run_ids = out.failing_run_ids;
                    best_failure_message = out.failure_message;
                    n = 2;
                    continue 'outer;
                }
                EvalResult::Outcome(_) => {}
            }
        }

        if n_eff > 2 {
            for i in 0..n_eff {
                let start = (i * len) / n_eff;
                let end = ((i + 1) * len) / n_eff;
                let mut comp = Vec::with_capacity(len - (end - start));
                comp.extend_from_slice(&best[..start]);
                comp.extend_from_slice(&best[end..]);
                match eval.eval(&comp)? {
                    EvalResult::BudgetExhausted => {
                        truncated = true;
                        break 'outer;
                    }
                    EvalResult::InvalidProbe(bad) => {
                        return Ok(eval.build_inconclusive_report(cfg.jobs, initial_tests, bad));
                    }
                    EvalResult::Outcome(out) if !out.passed => {
                        best = comp;
                        best_failing_run_ids = out.failing_run_ids;
                        best_failure_message = out.failure_message;
                        n = (n_eff - 1).max(2);
                        continue 'outer;
                    }
                    EvalResult::Outcome(_) => {}
                }
            }
        }

        if n_eff >= len {
            break;
        }
        n = (n_eff * 2).min(len);
    }

    if !truncated && best.len() >= 2 {
        for test in &best {
            let solo = std::slice::from_ref(test);
            match eval.eval(solo)? {
                EvalResult::BudgetExhausted => {
                    truncated = true;
                    break;
                }
                EvalResult::InvalidProbe(bad) => {
                    return Ok(eval.build_inconclusive_report(cfg.jobs, initial_tests, bad));
                }
                EvalResult::Outcome(out) if !out.passed => {
                    best = vec![test.clone()];
                    best_failing_run_ids = out.failing_run_ids;
                    best_failure_message = out.failure_message;
                    break;
                }
                EvalResult::Outcome(_) => {}
            }
        }
    }

    let (status, colliding_pair) = if truncated {
        ("budget_exhausted", None)
    } else if best.len() == 1 {
        ("standalone_failure", None)
    } else if best.len() == 2 {
        ("found_pair", Some((best[0].clone(), best[1].clone())))
    } else {
        ("found_minimal_set", None)
    };

    Ok(eval.build_report(
        status,
        cfg.jobs,
        initial_tests,
        best,
        colliding_pair,
        truncated,
        best_failing_run_ids,
        best_failure_message,
    ))
}

/// Minimize a failing concurrent test set into a minimal colliding subset by executing each
/// candidate subset concurrently with `run_subset_concurrently`.
pub fn bisect_parallel_tests<F>(
    tests: &[String],
    cfg: &BisectParallelConfig,
    run_one: F,
) -> Result<BisectParallelReport>
where
    F: Fn(&str) -> Result<BisectParallelSingleOutcome> + Sync,
{
    bisect_parallel_subsets(tests, cfg, |subset| {
        run_subset_concurrently(subset, cfg.jobs, &run_one)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tempfile::TempDir;

    struct LockGuard<'a> {
        path: &'a Path,
    }

    impl<'a> Drop for LockGuard<'a> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.path);
        }
    }

    fn test_names(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("t{i}")).collect()
    }

    #[test]
    fn finds_concurrent_colliding_pair_with_real_parallel_overlap() {
        let dir = TempDir::new().expect("tempdir");
        let lock_path = dir.path().join("shared.lock");
        let tests = test_names(10);
        let cfg = BisectParallelConfig {
            jobs: 2,
            max_runs: 100,
        };

        let report = bisect_parallel_tests(&tests, &cfg, |test| {
            if test == "t3" || test == "t7" {
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
                {
                    Ok(_file) => {
                        let _guard = LockGuard { path: &lock_path };
                        std::thread::sleep(Duration::from_millis(15));
                        Ok(BisectParallelSingleOutcome {
                            test: test.to_string(),
                            passed: true,
                            outcome_class: Some(OutcomeClass::TargetPass),
                            run_id: Some(format!("run-{test}-ok")),
                            failure_message: None,
                        })
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        Ok(BisectParallelSingleOutcome {
                            test: test.to_string(),
                            passed: false,
                            outcome_class: Some(OutcomeClass::TargetFailure),
                            run_id: Some(format!("run-{test}-fail")),
                            failure_message: Some(format!(
                                "{test} collided on shared lock file"
                            )),
                        })
                    }
                    Err(err) => Err(err.into()),
                }
            } else {
                Ok(BisectParallelSingleOutcome {
                    test: test.to_string(),
                    passed: true,
                    outcome_class: Some(OutcomeClass::TargetPass),
                    run_id: Some(format!("run-{test}-ok")),
                    failure_message: None,
                })
            }
        })
        .expect("bisect_parallel_tests should succeed");

        assert_eq!(report.status, "found_pair");
        assert_eq!(
            report.colliding_pair,
            Some(("t3".to_string(), "t7".to_string()))
        );
        assert_eq!(
            report.minimal_set,
            vec!["t3".to_string(), "t7".to_string()]
        );
        assert!(!report.truncated_by_budget);
        assert!(!report.failing_run_ids.is_empty());
        assert!(report
            .failure_message
            .as_deref()
            .unwrap_or("")
            .contains("collided on shared lock file"));

        // Verify both pass solo!
        let solo_t3 = run_subset_concurrently(&["t3".to_string()], 2, |test| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
                .map(|_| {
                    let _guard = LockGuard { path: &lock_path };
                    std::thread::sleep(Duration::from_millis(15));
                    BisectParallelSingleOutcome {
                        test: test.to_string(),
                        passed: true,
                        outcome_class: Some(OutcomeClass::TargetPass),
                        run_id: None,
                        failure_message: None,
                    }
                })
                .map_err(Into::into)
        })
        .expect("solo t3");
        assert!(solo_t3.passed);
    }

    #[test]
    fn finds_three_way_concurrent_collision() {
        let active = AtomicUsize::new(0);
        let tests = test_names(8);
        let cfg = BisectParallelConfig {
            jobs: 4,
            max_runs: 100,
        };

        let report = bisect_parallel_tests(&tests, &cfg, |test| {
            if test == "t1" || test == "t4" || test == "t6" {
                active.fetch_add(1, Ordering::SeqCst);
                let mut saw_three = false;
                for _ in 0..20 {
                    if active.load(Ordering::SeqCst) >= 3 {
                        saw_three = true;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(BisectParallelSingleOutcome {
                    test: test.to_string(),
                    passed: !saw_three,
                    outcome_class: None,
                    run_id: Some(format!("run-{test}")),
                    failure_message: if saw_three {
                        Some(format!("{test} observed 3-way concurrency"))
                    } else {
                        None
                    },
                })
            } else {
                Ok(BisectParallelSingleOutcome {
                    test: test.to_string(),
                    passed: true,
                    outcome_class: None,
                    run_id: Some(format!("run-{test}")),
                    failure_message: None,
                })
            }
        })
        .expect("3-way bisect should succeed");

        assert_eq!(report.status, "found_minimal_set");
        assert_eq!(report.colliding_pair, None);
        assert_eq!(
            report.minimal_set,
            vec!["t1".to_string(), "t4".to_string(), "t6".to_string()]
        );
        assert!(!report.truncated_by_budget);
        assert_eq!(report.failing_run_ids.len(), 3);
    }

    #[test]
    fn detects_standalone_failure_and_all_passed_and_budget_exhausted() {
        let tests = test_names(6);
        let cfg = BisectParallelConfig::default();

        // 1. Standalone failure (t4 always fails even solo).
        let standalone = bisect_parallel_tests(&tests, &cfg, |test| {
            let passed = test != "t4";
            Ok(BisectParallelSingleOutcome {
                test: test.to_string(),
                passed,
                outcome_class: None,
                run_id: Some(format!("run-{test}")),
                failure_message: if passed {
                    None
                } else {
                    Some("solo boom".to_string())
                },
            })
        })
        .expect("standalone failure");
        assert_eq!(standalone.status, "standalone_failure");
        assert_eq!(standalone.minimal_set, vec!["t4".to_string()]);
        assert_eq!(standalone.colliding_pair, None);
        assert!(!standalone.truncated_by_budget);
        assert_eq!(standalone.failing_run_ids, vec!["run-t4".to_string()]);
        assert_eq!(standalone.failure_message.as_deref(), Some("solo boom"));

        // 2. Single-test standalone failure.
        let single = bisect_parallel_tests(&["t0".to_string()], &cfg, |test| {
            Ok(BisectParallelSingleOutcome {
                test: test.to_string(),
                passed: false,
                outcome_class: None,
                run_id: Some("run-single".to_string()),
                failure_message: Some("single failed".to_string()),
            })
        })
        .expect("single standalone failure");
        assert_eq!(single.status, "standalone_failure");
        assert_eq!(single.minimal_set, vec!["t0".to_string()]);
        assert_eq!(single.runs_executed, 1);

        // 3. All passed.
        let all_passed = bisect_parallel_tests(&tests, &cfg, |test| {
            Ok(BisectParallelSingleOutcome {
                test: test.to_string(),
                passed: true,
                outcome_class: None,
                run_id: Some(format!("run-{test}")),
                failure_message: None,
            })
        })
        .expect("all passed");
        assert_eq!(all_passed.status, "all_passed");
        assert!(all_passed.minimal_set.is_empty());
        assert_eq!(all_passed.colliding_pair, None);
        assert_eq!(all_passed.runs_executed, 1);
        assert!(!all_passed.truncated_by_budget);

        // 4. Budget exhausted during bisection.
        let tight_cfg = BisectParallelConfig {
            jobs: 2,
            max_runs: 2,
        };
        let budget_exhausted = bisect_parallel_subsets(&tests, &tight_cfg, |subset| {
            let has_pair = subset.contains(&"t1".to_string()) && subset.contains(&"t5".to_string());
            Ok(BisectParallelSubsetOutcome {
                passed: !has_pair,
                outcomes: Vec::new(),
                failing_run_ids: if has_pair {
                    vec!["run-pair".to_string()]
                } else {
                    Vec::new()
                },
                failure_message: if has_pair {
                    Some("pair failed".to_string())
                } else {
                    None
                },
                invalid_outcome_class: None,
                invalid_run_id: None,
            })
        })
        .expect("budget exhausted");
        assert_eq!(budget_exhausted.status, "budget_exhausted");
        assert!(budget_exhausted.truncated_by_budget);
        assert_eq!(budget_exhausted.runs_executed, 2);
        assert_eq!(budget_exhausted.colliding_pair, None);
    }

    #[test]
    fn validates_inputs_and_shares_order_insensitive_cache() {
        let cfg = BisectParallelConfig::default();
        assert!(bisect_parallel_subsets(&[], &cfg, |_| unreachable!()).is_err());
        assert!(bisect_parallel_subsets(
            &["t0".to_string()],
            &BisectParallelConfig {
                jobs: 0,
                max_runs: 10
            },
            |_| unreachable!()
        )
        .is_err());
        assert!(bisect_parallel_subsets(
            &["t0".to_string()],
            &BisectParallelConfig {
                jobs: 2,
                max_runs: 0
            },
            |_| unreachable!()
        )
        .is_err());
        assert!(run_subset_concurrently(&[], 0, |_| unreachable!()).is_err());

        let empty = run_subset_concurrently(&[], 2, |_| unreachable!()).expect("empty subset");
        assert!(empty.passed);
        assert!(empty.outcomes.is_empty());

        let mut eval = Evaluator::new(
            |subset: &[String]| {
                Ok(BisectParallelSubsetOutcome {
                    passed: subset.len() < 2,
                    outcomes: Vec::new(),
                    failing_run_ids: Vec::new(),
                    failure_message: None,
                    invalid_outcome_class: None,
                    invalid_run_id: None,
                })
            },
            10,
        );
        let first = eval
            .eval(&["b".to_string(), "a".to_string()])
            .expect("first");
        assert!(matches!(first, EvalResult::Outcome(o) if !o.passed));
        let second = eval
            .eval(&["a".to_string(), "b".to_string()])
            .expect("second");
        assert!(matches!(second, EvalResult::Outcome(o) if !o.passed));
        assert_eq!(eval.runs_executed, 1);
        assert_eq!(eval.cache_hits, 1);
        assert_eq!(eval.history[0].tests, vec!["b".to_string(), "a".to_string()]);
        assert_eq!(eval.history[1].tests, vec!["a".to_string(), "b".to_string()]);
        assert!(eval.history[1].cached);
    }

    #[test]
    fn harness_error_and_target_not_reached_in_parallel_probe_yield_inconclusive() {
        let tests = test_names(6);
        let cfg = BisectParallelConfig {
            jobs: 2,
            max_runs: 50,
        };

        for (idx, cls) in [OutcomeClass::HarnessError, OutcomeClass::TargetNotReached]
            .into_iter()
            .enumerate()
        {
            let calls = AtomicUsize::new(0);
            let report = bisect_parallel_tests(&tests, &cfg, |test| {
                if test == "t2" {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    // Return invalid outcome once the subset is narrowed (when t2 is evaluated
                    // without t0), so we verify mid-bisection invalid probes yield inconclusive.
                    if n >= 2 {
                        return Ok(BisectParallelSingleOutcome {
                            test: test.to_string(),
                            passed: false,
                            outcome_class: Some(cls),
                            run_id: Some(format!("run-invalid-{idx}-{n}")),
                            failure_message: Some(format!("bad probe {cls}")),
                        });
                    }
                }
                let passed = !(test == "t1" || test == "t4");
                Ok(BisectParallelSingleOutcome {
                    test: test.to_string(),
                    passed,
                    outcome_class: Some(if passed {
                        OutcomeClass::TargetPass
                    } else {
                        OutcomeClass::TargetFailure
                    }),
                    run_id: Some(format!("run-{test}")),
                    failure_message: (!passed).then(|| format!("{test} failed")),
                })
            })
            .expect("bisect_parallel_tests should succeed");

            assert!(calls.load(Ordering::SeqCst) >= 3);
            assert_eq!(report.status, "inconclusive");
            assert_eq!(report.colliding_pair, None);
            assert!(report.minimal_set.is_empty());
            assert!(report.failing_run_ids.is_empty());
            assert_eq!(report.invalid_outcome_class, Some(cls));
            let rid = report.invalid_run_id.as_deref().expect("invalid_run_id");
            assert!(rid.starts_with(&format!("run-invalid-{idx}-")));
            let msg = report.failure_message.as_deref().expect("failure_message");
            assert!(msg.contains(rid));
            assert!(msg.contains(cls.as_str()));
        }
    }

    #[test]
    fn transient_invalid_probe_recovers_on_retry_in_parallel_bisect() {
        let tests = test_names(6);
        let cfg = BisectParallelConfig {
            jobs: 2,
            max_runs: 50,
        };
        let mut t1_t4_pair_calls = 0usize;

        let report = bisect_parallel_subsets(&tests, &cfg, |subset| {
            if subset.contains(&"t1".to_string())
                && subset.contains(&"t4".to_string())
                && subset.len() == 3
            {
                t1_t4_pair_calls += 1;
                if t1_t4_pair_calls == 1 {
                    return Ok(aggregate_subset_outcome(vec![BisectParallelSingleOutcome {
                        test: "t1".to_string(),
                        passed: false,
                        outcome_class: Some(OutcomeClass::EnvironmentFailure),
                        run_id: Some("run-transient-env".to_string()),
                        failure_message: Some("ephemeral port in use".to_string()),
                    }]));
                }
            }
            let has_pair = subset.contains(&"t1".to_string()) && subset.contains(&"t4".to_string());
            Ok(BisectParallelSubsetOutcome {
                passed: !has_pair,
                outcomes: Vec::new(),
                failing_run_ids: if has_pair {
                    vec!["run-t1-t4".to_string()]
                } else {
                    Vec::new()
                },
                failure_message: has_pair.then(|| "collision t1 <-> t4".to_string()),
                invalid_outcome_class: None,
                invalid_run_id: None,
            })
        })
        .expect("transient invalid probe should recover");

        assert_eq!(t1_t4_pair_calls, 2);
        assert_eq!(report.status, "found_pair");
        assert_eq!(
            report.colliding_pair,
            Some(("t1".to_string(), "t4".to_string()))
        );
        assert_eq!(report.invalid_outcome_class, None);
        assert_eq!(report.invalid_run_id, None);
    }

    #[test]
    fn run_subset_concurrently_dispatches_initial_slots_to_distinct_workers() {
        // If one worker ever stole the second slot sequentially before the peer started, this
        // 2-party barrier inside `run_one` would hang forever.
        let pair_barrier = Barrier::new(2);
        let subset = vec!["t0".to_string(), "t1".to_string()];
        let out = run_subset_concurrently(&subset, 2, |test| {
            pair_barrier.wait();
            Ok(BisectParallelSingleOutcome {
                test: test.to_string(),
                passed: true,
                outcome_class: Some(OutcomeClass::TargetPass),
                run_id: None,
                failure_message: None,
            })
        })
        .expect("both workers must run simultaneously");
        assert!(out.passed);
        assert_eq!(out.outcomes.len(), 2);
    }

    #[test]
    fn ah_rust_06_partial_worker_spawn_failure_aborts_startup_gate_without_panic_or_deadlock() {
        let subset = test_names(4);
        let run_one_calls = AtomicUsize::new(0);
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        std::thread::spawn(move || {
            let res = run_subset_concurrently_impl(
                &subset,
                4,
                |_test| {
                    run_one_calls.fetch_add(1, Ordering::SeqCst);
                    unreachable!("run_one must not execute when startup gate is aborted")
                },
                &|worker_id| {
                    if worker_id == 2 {
                        // Give workers 0 and 1 time to enter StartupGate::wait_or_abort so we
                        // prove the Condvar abort wakes already-blocked workers cleanly.
                        std::thread::sleep(std::time::Duration::from_millis(25));
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "simulated OS thread spawn failure",
                        ));
                    }
                    Ok(())
                },
            );
            let _ = done_tx.send(res.map_err(|e| e.to_string()));
        });

        let result = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("partial spawn failure must wake workers and return cleanly without deadlock");
        let err = result.unwrap_err();
        assert!(
            err.contains("failed to spawn parallel bisect worker 2"),
            "{err}"
        );
        assert!(err.contains("simulated OS thread spawn failure"), "{err}");
    }
}
