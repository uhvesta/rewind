use crate::build_snapshot::{
    build_gradle_snapshot_args, evaluate_task_order_with_snapshot_cache_budgeted,
    AcceleratedEvalRequest, BuildPrefixSnapshotCache, BuildSnapshotStats,
};
use crate::gradle::{
    apply_snapshot_command_spec, auto_rewind_init_script_with, build_error_excerpt,
    discover_targeted_overlap_pairs, hash_output_files, normalize_build_failure_identity,
    parse_task_order_text, resolve_gradlew, resolve_jdk_env_for_snapshot, run_gradle_check_build,
    GradleCheckBuildParams, InitScriptLookupRoots,
};
use crate::jdk_toolchain::default_toolchains_root;
use crate::runner::env_is_truthy;
use crate::snapshot::{backend_for_mode, SnapshotCommandSpec, SnapshotMode, SnapshotRunConfig};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

/// Result of evaluating a single candidate Gradle task ordering.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskOrderEval {
    pub passed: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub output_hashes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub excerpt: String,
}

fn default_check_seeds() -> u64 {
    10
}

fn default_max_runs() -> usize {
    64
}

/// Configuration for task-graph critical-pair bisection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectTasksConfig {
    pub project_dir: String,
    #[serde(default)]
    pub tasks: Vec<String>,
    #[serde(default)]
    pub passing_order: Option<Vec<String>>,
    #[serde(default)]
    pub failing_order: Option<Vec<String>>,
    #[serde(default)]
    pub output_files: Vec<String>,
    #[serde(default)]
    pub gradle_args: Vec<String>,
    #[serde(default = "default_check_seeds")]
    pub check_seeds: u64,
    #[serde(default)]
    pub base_seed: u64,
    #[serde(default = "default_max_runs")]
    pub max_runs: usize,
    #[serde(default)]
    pub snapshot: SnapshotRunConfig,
}

impl Default for BisectTasksConfig {
    fn default() -> Self {
        Self {
            project_dir: String::new(),
            tasks: Vec::new(),
            passing_order: None,
            failing_order: None,
            output_files: Vec::new(),
            gradle_args: Vec::new(),
            check_seeds: default_check_seeds(),
            base_seed: 0,
            max_runs: default_max_runs(),
            snapshot: SnapshotRunConfig::default(),
        }
    }
}

/// Minimal conflicting producer/consumer task pair and synthesized Gradle fixes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CriticalTaskPair {
    pub producer_before_in_pass: String,
    pub consumer_after_in_pass: String,
    pub kotlin_fix: String,
    pub groovy_fix: String,
}

/// Explicit discovery outcome kind carried from `bisect_tasks` into `prove` so a silent
/// build failure (`passed == false`, empty excerpt) can never be misclassified as an
/// output-hash divergence during confirmation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BuildDiscoveryOutcomeKind {
    BuildFailure,
    OutputDivergence,
}

pub(crate) struct BisectTasksOutcome {
    pub report: BisectTasksReport,
    pub discovery_outcome: Option<BuildDiscoveryOutcomeKind>,
    pub signal_terminated: bool,
}

/// Report produced by task-order inversion interpolation + `ddmin` reduction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectTasksReport {
    pub status: String,
    pub passing_order: Vec<String>,
    pub failing_order: Vec<String>,
    pub interpolation_steps: usize,
    pub transition_index: Option<usize>,
    pub minimal_subset: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub critical_pass_order: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub critical_fail_order: Vec<String>,
    pub critical_pair: Option<CriticalTaskPair>,
    pub runs_executed: usize,
    pub cache_hits: usize,
    pub truncated_by_budget: bool,
    pub failure_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub divergent_output_paths: Vec<String>,
    pub lazy_config_note: String,
    pub diagnosis: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_stats: Option<BuildSnapshotStats>,
}

const LAZY_CONFIG_NOTE: &str = "Use TaskProvider lazy configuration (tasks.named(...) / tasks.register(...)) rather than eager tasks.getByName(...) to preserve configuration-cache compatibility and task avoidance.";

struct CachedEvaluator<F> {
    eval: F,
    max_runs: usize,
    runs_executed: usize,
    cache_hits: usize,
    cache: HashMap<Vec<String>, TaskOrderEval>,
}

impl<F> CachedEvaluator<F>
where
    F: FnMut(&[String], &mut usize) -> Result<Option<TaskOrderEval>>,
{
    fn new(eval: F, max_runs: usize) -> Self {
        Self::with_cache(eval, max_runs, HashMap::new())
    }

    fn with_cache(eval: F, max_runs: usize, cache: HashMap<Vec<String>, TaskOrderEval>) -> Self {
        Self {
            eval,
            max_runs,
            runs_executed: 0,
            cache_hits: 0,
            cache,
        }
    }

    fn run(&mut self, order: &[String]) -> Result<Option<TaskOrderEval>> {
        let key = order.to_vec();
        if let Some(cached) = self.cache.get(&key) {
            self.cache_hits += 1;
            return Ok(Some(cached.clone()));
        }
        let mut remaining = self.max_runs.saturating_sub(self.runs_executed);
        let before_remaining = remaining;
        let outcome = (self.eval)(order, &mut remaining)?;
        let spent = before_remaining.saturating_sub(remaining);
        self.runs_executed += spent;
        let Some(outcome) = outcome else {
            return Ok(None);
        };
        self.cache.insert(key, outcome.clone());
        Ok(Some(outcome))
    }
}

fn is_equivalent_pass(outcome: &TaskOrderEval, baseline: &TaskOrderEval) -> bool {
    outcome.passed
        && (baseline.output_hashes.is_empty() || outcome.output_hashes == baseline.output_hashes)
}

fn dedup_preserve(items: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item.clone());
        }
    }
    out
}

fn normalize_order_pair(
    passing_order: &[String],
    failing_order: &[String],
) -> (Vec<String>, Vec<String>) {
    let pass_dedup = dedup_preserve(passing_order);
    let fail_dedup = dedup_preserve(failing_order);

    let pass_set: BTreeSet<&str> = pass_dedup.iter().map(String::as_str).collect();
    let fail_set: BTreeSet<&str> = fail_dedup.iter().map(String::as_str).collect();

    let mut norm_pass = pass_dedup.clone();
    for t in &fail_dedup {
        if !pass_set.contains(t.as_str()) {
            norm_pass.push(t.clone());
        }
    }

    let mut norm_fail = fail_dedup.clone();
    for t in &pass_dedup {
        if !fail_set.contains(t.as_str()) {
            norm_fail.push(t.clone());
        }
    }

    (norm_pass, norm_fail)
}

/// Compact adjacent-swap interpolation transforming `start` into `target` in `len()` steps.
///
/// Stores only `start` and the compact sequence of adjacent swap indices (`swap_positions[k]`),
/// reconstructing requested state indices on demand rather than eagerly cloning `O(N^2)` task
/// vectors before binary search.
struct InversionInterpolation {
    start: Vec<String>,
    swap_positions: Vec<usize>,
}

impl InversionInterpolation {
    fn len(&self) -> usize {
        self.swap_positions.len()
    }

    /// Reconstruct the task order after applying the first `step` (`0..=len()`) adjacent swaps.
    fn state_at(&self, step: usize) -> Vec<String> {
        let mut state = self.start.clone();
        for &pos in &self.swap_positions[..step] {
            state.swap(pos, pos + 1);
        }
        state
    }
}

/// Build an adjacent-swap interpolation transforming `start` into `target`.
///
/// `swap_positions[k] = pos` means `state(k)` has `a = state[pos]` immediately before
/// `b = state[pos + 1]` and `state(k + 1)` swaps them so `b` precedes `a`.
fn build_inversion_interpolation(start: &[String], target: &[String]) -> InversionInterpolation {
    let mut current = start.to_vec();
    let mut swap_positions = Vec::new();

    for (i, wanted) in target.iter().enumerate() {
        let mut j = i;
        while j < current.len() && &current[j] != wanted {
            j += 1;
        }
        if j >= current.len() {
            continue;
        }
        while j > i {
            let pos = j - 1;
            current.swap(pos, pos + 1);
            swap_positions.push(pos);
            j -= 1;
        }
    }

    InversionInterpolation {
        start: start.to_vec(),
        swap_positions,
    }
}

fn filter_order(order: &[String], keep: &BTreeSet<&str>) -> Vec<String> {
    order
        .iter()
        .filter(|t| keep.contains(t.as_str()))
        .cloned()
        .collect()
}

fn build_critical_pair(producer: String, consumer: String) -> CriticalTaskPair {
    let kotlin_fix = format!(
        "tasks.named(\"{consumer}\") {{ mustRunAfter(\"{producer}\") }} // {LAZY_CONFIG_NOTE}"
    );
    let groovy_fix = format!(
        "tasks.named('{consumer}') {{ mustRunAfter('{producer}') }} // {LAZY_CONFIG_NOTE}"
    );
    CriticalTaskPair {
        producer_before_in_pass: producer,
        consumer_after_in_pass: consumer,
        kotlin_fix,
        groovy_fix,
    }
}

enum SubsetCheck {
    Reproduces(Option<String>, Vec<String>, Vec<String>),
    No,
    BudgetExhausted,
}

/// Return `Some((idx, a, b))` iff `pass_order` and `fail_order` have equal length >= 2,
/// are identical everywhere except `idx` and `idx + 1`, where `pass_order[idx] == fail_order[idx + 1]`,
/// `pass_order[idx + 1] == fail_order[idx]`, and `a != b`.
pub fn find_single_adjacent_swap(
    pass_order: &[String],
    fail_order: &[String],
) -> Option<(usize, String, String)> {
    if pass_order.len() != fail_order.len() || pass_order.len() < 2 {
        return None;
    }
    let idx = (0..pass_order.len()).find(|&i| pass_order[i] != fail_order[i])?;
    if idx + 1 >= pass_order.len() {
        return None;
    }
    let a = &pass_order[idx];
    let b = &pass_order[idx + 1];
    if a == b || a != &fail_order[idx + 1] || b != &fail_order[idx] {
        return None;
    }
    if (idx + 2..pass_order.len()).any(|j| pass_order[j] != fail_order[j]) {
        return None;
    }
    Some((idx, a.clone(), b.clone()))
}

/// Returns `true` when `excerpt` contains at least one non-boilerplate line establishing a
/// substantive build failure identity.
pub(crate) fn has_substantive_build_failure_identity(excerpt: &str) -> bool {
    normalize_build_failure_identity(excerpt).is_some()
}

/// Normalize a failing Gradle error excerpt (stripping summary/boilerplate lines) and compare
/// substantive failure identity across two evaluations.
/// Both runs must fail (`!passed`) with matching non-empty substantive failure identities.
pub(crate) fn build_failure_identity_matches(a: &TaskOrderEval, b: &TaskOrderEval) -> bool {
    if a.passed || b.passed {
        return false;
    }
    match (
        normalize_build_failure_identity(&a.excerpt),
        normalize_build_failure_identity(&b.excerpt),
    ) {
        (Some(na), Some(nb)) => na == nb,
        _ => false,
    }
}

/// Sorted relative output paths whose SHA-256 digests differ (or appear on only one side)
/// between two build evaluations.
pub(crate) fn divergent_output_paths(
    a_hashes: &BTreeMap<String, String>,
    b_hashes: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for (path, hash) in a_hashes {
        if b_hashes.get(path) != Some(hash) {
            paths.insert(path.clone());
        }
    }
    for (path, hash) in b_hashes {
        if a_hashes.get(path) != Some(hash) {
            paths.insert(path.clone());
        }
    }
    paths.into_iter().collect()
}

fn matches_original_build_failure(
    candidate: &TaskOrderEval,
    pass_baseline: &TaskOrderEval,
    original_fail: &TaskOrderEval,
) -> bool {
    if !original_fail.passed {
        build_failure_identity_matches(original_fail, candidate)
    } else {
        if !candidate.passed || pass_baseline.output_hashes.is_empty() {
            return false;
        }
        let expected_paths =
            divergent_output_paths(&pass_baseline.output_hashes, &original_fail.output_hashes);
        if expected_paths.is_empty() {
            return false;
        }
        let candidate_paths =
            divergent_output_paths(&pass_baseline.output_hashes, &candidate.output_hashes);
        candidate_paths == expected_paths
    }
}

struct PreparedBaselines {
    norm_pass: Vec<String>,
    norm_fail: Vec<String>,
    interp: InversionInterpolation,
    base_eval: TaskOrderEval,
    end_eval: TaskOrderEval,
}

enum BaselinePreparation {
    Ready(PreparedBaselines),
    EarlyReport(BisectTasksReport),
}

fn prepare_bisection_baselines<F>(
    runner: &mut CachedEvaluator<F>,
    passing_order: &[String],
    failing_order: &[String],
) -> Result<BaselinePreparation>
where
    F: FnMut(&[String], &mut usize) -> Result<Option<TaskOrderEval>>,
{
    let (mut norm_pass, mut norm_fail) = normalize_order_pair(passing_order, failing_order);
    let mut interp = build_inversion_interpolation(&norm_pass, &norm_fail);
    let m = interp.len();

    let Some(mut base_eval) = runner.run(&norm_pass)? else {
        return Ok(BaselinePreparation::EarlyReport(BisectTasksReport {
            status: "budget_exhausted".to_string(),
            passing_order: norm_pass,
            failing_order: norm_fail,
            interpolation_steps: m,
            transition_index: None,
            minimal_subset: Vec::new(),
            critical_pass_order: Vec::new(),
            critical_fail_order: Vec::new(),
            critical_pair: None,
            runs_executed: runner.runs_executed,
            cache_hits: runner.cache_hits,
            truncated_by_budget: true,
            failure_excerpt: None,
            divergent_output_paths: Vec::new(),
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: "Evaluation budget exhausted before baseline passing order could run."
                .to_string(),
            snapshot_stats: None,
        }));
    };

    if m == 0 {
        if !base_eval.passed {
            return Ok(BaselinePreparation::EarlyReport(BisectTasksReport {
                status: "baseline_failed".to_string(),
                passing_order: norm_pass,
                failing_order: norm_fail,
                interpolation_steps: 0,
                transition_index: None,
                minimal_subset: Vec::new(),
                critical_pass_order: Vec::new(),
                critical_fail_order: Vec::new(),
                critical_pair: None,
                runs_executed: runner.runs_executed,
                cache_hits: runner.cache_hits,
                truncated_by_budget: false,
                failure_excerpt: non_empty_string(&base_eval.excerpt).or_else(|| {
                    Some("Baseline identical-order evaluation failed with no output.".to_string())
                }),
                divergent_output_paths: Vec::new(),
                lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
                diagnosis: "Passing and failing task orders normalized to the identical order, and that baseline order failed; two distinct orders are required to bisect or establish a deterministic build failure.".to_string(),
                snapshot_stats: None,
            }));
        }
        return Ok(BaselinePreparation::EarlyReport(BisectTasksReport {
            status: "no_conflict".to_string(),
            passing_order: norm_pass,
            failing_order: norm_fail,
            interpolation_steps: 0,
            transition_index: None,
            minimal_subset: Vec::new(),
            critical_pass_order: Vec::new(),
            critical_fail_order: Vec::new(),
            critical_pair: None,
            runs_executed: runner.runs_executed,
            cache_hits: runner.cache_hits,
            truncated_by_budget: false,
            failure_excerpt: None,
            divergent_output_paths: Vec::new(),
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: "Passing and failing task orders have zero inversions.".to_string(),
            snapshot_stats: None,
        }));
    }

    let end_order = interp.state_at(m);
    let Some(mut end_eval) = runner.run(&end_order)? else {
        return Ok(BaselinePreparation::EarlyReport(BisectTasksReport {
            status: "budget_exhausted".to_string(),
            passing_order: norm_pass,
            failing_order: norm_fail,
            interpolation_steps: m,
            transition_index: None,
            minimal_subset: Vec::new(),
            critical_pass_order: Vec::new(),
            critical_fail_order: Vec::new(),
            critical_pair: None,
            runs_executed: runner.runs_executed,
            cache_hits: runner.cache_hits,
            truncated_by_budget: true,
            failure_excerpt: (!base_eval.passed)
                .then(|| non_empty_string(&base_eval.excerpt))
                .flatten(),
            divergent_output_paths: Vec::new(),
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: "Evaluation budget exhausted before failing order could run.".to_string(),
            snapshot_stats: None,
        }));
    };

    if !base_eval.passed && end_eval.passed {
        // The caller supplied the failing order as passing_order and vice versa; flip direction
        // and bisect the genuine pass-to-fail transition rather than misclassifying as deterministic.
        std::mem::swap(&mut norm_pass, &mut norm_fail);
        std::mem::swap(&mut base_eval, &mut end_eval);
        interp = build_inversion_interpolation(&norm_pass, &norm_fail);
    } else if !base_eval.passed && !end_eval.passed {
        let base_id = normalize_build_failure_identity(&base_eval.excerpt);
        let end_id = normalize_build_failure_identity(&end_eval.excerpt);
        let (status, diagnosis) = match (base_id, end_id) {
            (Some(na), Some(nb)) if na == nb => (
                "both_orders_failed",
                "Both distinct task orders failed with matching failure identity; build failure may be task-order independent.",
            ),
            (Some(_), Some(_)) => (
                "different_failures",
                "Both distinct task orders failed, but with different failure identities; cannot bisect a pass-to-fail transition or conclude a deterministic build failure.",
            ),
            _ => (
                "inconclusive",
                "Both distinct task orders failed, but substantive failure identity could not be established (empty or Gradle boilerplate-only output); cannot bisect or conclude a deterministic build failure.",
            ),
        };
        return Ok(BaselinePreparation::EarlyReport(BisectTasksReport {
            status: status.to_string(),
            passing_order: norm_pass,
            failing_order: norm_fail,
            interpolation_steps: m,
            transition_index: None,
            minimal_subset: Vec::new(),
            critical_pass_order: Vec::new(),
            critical_fail_order: Vec::new(),
            critical_pair: None,
            runs_executed: runner.runs_executed,
            cache_hits: runner.cache_hits,
            truncated_by_budget: false,
            failure_excerpt: non_empty_string(&base_eval.excerpt)
                .or_else(|| non_empty_string(&end_eval.excerpt)),
            divergent_output_paths: Vec::new(),
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: diagnosis.to_string(),
            snapshot_stats: None,
        }));
    } else if is_equivalent_pass(&end_eval, &base_eval) {
        return Ok(BaselinePreparation::EarlyReport(BisectTasksReport {
            status: "failing_order_passed".to_string(),
            passing_order: norm_pass,
            failing_order: norm_fail,
            interpolation_steps: m,
            transition_index: None,
            minimal_subset: Vec::new(),
            critical_pass_order: Vec::new(),
            critical_fail_order: Vec::new(),
            critical_pair: None,
            runs_executed: runner.runs_executed,
            cache_hits: runner.cache_hits,
            truncated_by_budget: false,
            failure_excerpt: None,
            divergent_output_paths: Vec::new(),
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: "Supposed failing_order passed with identical outputs; no conflict reproduced."
                .to_string(),
            snapshot_stats: None,
        }));
    }

    Ok(BaselinePreparation::Ready(PreparedBaselines {
        norm_pass,
        norm_fail,
        interp,
        base_eval,
        end_eval,
    }))
}

/// Bisect a passing vs failing task ordering into the exact critical adjacent pair `(a, b)`
/// and apply `ddmin` subset reduction over unrelated tasks to confirm the minimal conflict.
pub fn bisect_task_order_with_eval<F>(
    passing_order: &[String],
    failing_order: &[String],
    max_runs: usize,
    eval: F,
) -> Result<BisectTasksReport>
where
    F: FnMut(&[String]) -> Result<TaskOrderEval>,
{
    bisect_task_order_with_eval_and_outcome(passing_order, failing_order, max_runs, eval)
        .map(|outcome| outcome.report)
}

pub(crate) fn bisect_task_order_with_eval_and_outcome<F>(
    passing_order: &[String],
    failing_order: &[String],
    max_runs: usize,
    mut eval: F,
) -> Result<BisectTasksOutcome>
where
    F: FnMut(&[String]) -> Result<TaskOrderEval>,
{
    bisect_task_order_with_budgeted_eval_and_outcome(
        passing_order,
        failing_order,
        max_runs,
        |order, remaining| {
            if *remaining == 0 {
                return Ok(None);
            }
            *remaining -= 1;
            eval(order).map(Some)
        },
    )
}

pub(crate) fn bisect_task_order_with_budgeted_eval_and_outcome<F>(
    passing_order: &[String],
    failing_order: &[String],
    max_runs: usize,
    eval: F,
) -> Result<BisectTasksOutcome>
where
    F: FnMut(&[String], &mut usize) -> Result<Option<TaskOrderEval>>,
{
    if passing_order.is_empty() || failing_order.is_empty() {
        bail!("both passing_order and failing_order must be non-empty");
    }
    if max_runs == 0 {
        bail!("max_runs must be >= 1");
    }

    let mut runner = CachedEvaluator::new(eval, max_runs);
    let (norm_pass, norm_fail) = normalize_order_pair(passing_order, failing_order);
    let interp_len = build_inversion_interpolation(&norm_pass, &norm_fail).len();
    let ready = match prepare_bisection_baselines(&mut runner, passing_order, failing_order) {
        Ok(BaselinePreparation::EarlyReport(report)) => {
            let discovery_outcome = match report.status.as_str() {
                "both_orders_failed" | "baseline_failed" => {
                    Some(BuildDiscoveryOutcomeKind::BuildFailure)
                }
                _ => None,
            };
            return Ok(BisectTasksOutcome {
                report,
                discovery_outcome,
                signal_terminated: false,
            });
        }
        Ok(BaselinePreparation::Ready(ready)) => ready,
        Err(err) => {
            if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                return Ok(BisectTasksOutcome {
                    report: build_signal_inconclusive_bisect_report(
                        norm_pass,
                        norm_fail,
                        interp_len,
                        runner.runs_executed,
                        runner.cache_hits,
                        sig_err,
                    ),
                    discovery_outcome: None,
                    signal_terminated: true,
                });
            }
            return Err(err);
        }
    };
    match bisect_ready_baselines(&mut runner, ready, max_runs) {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                return Ok(BisectTasksOutcome {
                    report: build_signal_inconclusive_bisect_report(
                        norm_pass,
                        norm_fail,
                        interp_len,
                        runner.runs_executed,
                        runner.cache_hits,
                        sig_err,
                    ),
                    discovery_outcome: None,
                    signal_terminated: true,
                });
            }
            Err(err)
        }
    }
}

fn bisect_ready_baselines<F>(
    runner: &mut CachedEvaluator<F>,
    ready: PreparedBaselines,
    max_runs: usize,
) -> Result<BisectTasksOutcome>
where
    F: FnMut(&[String], &mut usize) -> Result<Option<TaskOrderEval>>,
{
    let PreparedBaselines {
        norm_pass,
        norm_fail,
        interp,
        base_eval,
        end_eval,
    } = ready;
    let m = interp.len();
    let discovery_outcome = if !end_eval.passed {
        BuildDiscoveryOutcomeKind::BuildFailure
    } else {
        BuildDiscoveryOutcomeKind::OutputDivergence
    };

    let mut last_failure_excerpt = non_empty_string(&end_eval.excerpt);

    // Binary search over [0..m] to find exact transition (state_at(lo) passes, state_at(lo+1) fails).
    let mut lo = 0usize;
    let mut hi = m;
    let mut truncated_by_budget = false;

    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let mid_order = interp.state_at(mid);
        match runner.run(&mid_order)? {
            None => {
                truncated_by_budget = true;
                break;
            }
            Some(mid_eval) => {
                if is_equivalent_pass(&mid_eval, &base_eval) {
                    lo = mid;
                } else if matches_original_build_failure(&mid_eval, &base_eval, &end_eval) {
                    if let Some(ex) = non_empty_string(&mid_eval.excerpt) {
                        last_failure_excerpt = Some(ex);
                    }
                    hi = mid;
                } else {
                    let insufficient_identity = !end_eval.passed
                        && !mid_eval.passed
                        && (!has_substantive_build_failure_identity(&end_eval.excerpt)
                            || !has_substantive_build_failure_identity(&mid_eval.excerpt));
                    let (status, diagnosis) = if insufficient_identity {
                        (
                            "inconclusive",
                            format!(
                                "Intermediate task order at interpolation step {mid}/{m} failed without establishing substantive failure identity (empty or Gradle boilerplate-only output); cannot isolate the original failure."
                            ),
                        )
                    } else {
                        (
                            "different_failures",
                            format!(
                                "Intermediate task order at interpolation step {mid}/{m} failed or diverged with a different failure identity than the original failing order; cannot isolate the original failure."
                            ),
                        )
                    };
                    return Ok(BisectTasksOutcome {
                        report: BisectTasksReport {
                            status: status.to_string(),
                            passing_order: norm_pass,
                            failing_order: norm_fail,
                            interpolation_steps: m,
                            transition_index: None,
                            minimal_subset: Vec::new(),
                            critical_pass_order: Vec::new(),
                            critical_fail_order: Vec::new(),
                            critical_pair: None,
                            runs_executed: runner.runs_executed,
                            cache_hits: runner.cache_hits,
                            truncated_by_budget: false,
                            failure_excerpt: non_empty_string(&end_eval.excerpt),
                            divergent_output_paths: Vec::new(),
                            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
                            diagnosis,
                            snapshot_stats: None,
                        },
                        discovery_outcome: Some(discovery_outcome),
                        signal_terminated: false,
                    });
                }
            }
        }
    }

    if truncated_by_budget && lo + 1 < hi {
        return Ok(BisectTasksOutcome {
            report: BisectTasksReport {
                status: "budget_exhausted".to_string(),
                passing_order: norm_pass,
                failing_order: norm_fail,
                interpolation_steps: m,
                transition_index: None,
                minimal_subset: interp.state_at(hi),
                critical_pass_order: Vec::new(),
                critical_fail_order: Vec::new(),
                critical_pair: None,
                runs_executed: runner.runs_executed,
                cache_hits: runner.cache_hits,
                truncated_by_budget: true,
                failure_excerpt: last_failure_excerpt,
                divergent_output_paths: Vec::new(),
                lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
                diagnosis: format!(
                    "Evaluation budget ({max_runs}) exhausted during binary search at window [{lo}..{hi}]."
                ),
                snapshot_stats: None,
            },
            discovery_outcome: Some(discovery_outcome),
            signal_terminated: false,
        });
    }

    let pass_k = interp.state_at(lo);
    let swap_pos = interp.swap_positions[lo];
    let producer = pass_k[swap_pos].clone();
    let consumer = pass_k[swap_pos + 1].clone();
    let mut fail_k1 = pass_k.clone();
    fail_k1.swap(swap_pos, swap_pos + 1);

    // Reduce unrelated tasks with ddmin while always retaining {producer, consumer}.
    let unrelated: Vec<String> = pass_k
        .iter()
        .filter(|t| *t != &producer && *t != &consumer)
        .cloned()
        .collect();

    let mut test_unrelated = |subset: &[String]| -> Result<SubsetCheck> {
        let mut keep: BTreeSet<&str> = BTreeSet::new();
        keep.insert(producer.as_str());
        keep.insert(consumer.as_str());
        for t in subset {
            keep.insert(t.as_str());
        }
        let sub_pass = filter_order(&pass_k, &keep);
        let sub_fail = filter_order(&fail_k1, &keep);

        let Some(p_eval) = runner.run(&sub_pass)? else {
            return Ok(SubsetCheck::BudgetExhausted);
        };
        if !is_equivalent_pass(&p_eval, &base_eval) {
            return Ok(SubsetCheck::No);
        }
        let Some(f_eval) = runner.run(&sub_fail)? else {
            return Ok(SubsetCheck::BudgetExhausted);
        };
        if matches_original_build_failure(&f_eval, &p_eval, &end_eval) {
            Ok(SubsetCheck::Reproduces(
                non_empty_string(&f_eval.excerpt),
                sub_pass,
                sub_fail,
            ))
        } else {
            Ok(SubsetCheck::No)
        }
    };

    let mut minimal_unrelated = unrelated.clone();
    let mut critical_pass_order = pass_k.clone();
    let mut critical_fail_order = fail_k1.clone();
    if !unrelated.is_empty() {
        match test_unrelated(&[])? {
            SubsetCheck::BudgetExhausted => {
                truncated_by_budget = true;
            }
            SubsetCheck::Reproduces(ex, sub_pass, sub_fail) => {
                if ex.is_some() {
                    last_failure_excerpt = ex;
                }
                critical_pass_order = sub_pass;
                critical_fail_order = sub_fail;
                minimal_unrelated.clear();
            }
            SubsetCheck::No => {
                let mut current = unrelated;
                let mut n = 2usize;
                while current.len() >= 2 {
                    let n_clamped = n.min(current.len());
                    let chunk_len = current.len().div_ceil(n_clamped);
                    let mut reduced = false;

                    for start in (0..current.len()).step_by(chunk_len) {
                        let end = (start + chunk_len).min(current.len());
                        let mut complement =
                            Vec::with_capacity(current.len() - (end - start));
                        complement.extend_from_slice(&current[..start]);
                        complement.extend_from_slice(&current[end..]);

                        match test_unrelated(&complement)? {
                            SubsetCheck::BudgetExhausted => {
                                truncated_by_budget = true;
                                break;
                            }
                            SubsetCheck::Reproduces(ex, sub_pass, sub_fail) => {
                                if ex.is_some() {
                                    last_failure_excerpt = ex;
                                }
                                critical_pass_order = sub_pass;
                                critical_fail_order = sub_fail;
                                current = complement;
                                n = (n_clamped - 1).max(2);
                                reduced = true;
                                break;
                            }
                            SubsetCheck::No => {}
                        }
                    }

                    if truncated_by_budget {
                        break;
                    }
                    if reduced {
                        continue;
                    }
                    if n_clamped >= current.len() {
                        break;
                    }
                    n = (n_clamped * 2).min(current.len());
                }
                minimal_unrelated = current;
            }
        }
    }

    let mut keep_final: BTreeSet<&str> = BTreeSet::new();
    keep_final.insert(producer.as_str());
    keep_final.insert(consumer.as_str());
    for t in &minimal_unrelated {
        keep_final.insert(t.as_str());
    }
    let minimal_subset = filter_order(&pass_k, &keep_final);

    let critical_pair = build_critical_pair(producer.clone(), consumer.clone());
    let diagnosis = format!(
        "Critical task-order pair found at inversion step {lo}/{m}: `{producer}` must run before `{consumer}` (reduced from {} tasks to {} minimal tasks). Fix: {}",
        norm_pass.len(),
        minimal_subset.len(),
        critical_pair.kotlin_fix
    );

    let report_divergent_paths = if end_eval.passed {
        divergent_output_paths(&base_eval.output_hashes, &end_eval.output_hashes)
    } else {
        Vec::new()
    };

    Ok(BisectTasksOutcome {
        report: BisectTasksReport {
            status: "found_critical_pair".to_string(),
            passing_order: norm_pass,
            failing_order: norm_fail,
            interpolation_steps: m,
            transition_index: Some(lo),
            minimal_subset,
            critical_pass_order,
            critical_fail_order,
            critical_pair: Some(critical_pair),
            runs_executed: runner.runs_executed,
            cache_hits: runner.cache_hits,
            truncated_by_budget,
            failure_excerpt: last_failure_excerpt,
            divergent_output_paths: report_divergent_paths,
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis,
            snapshot_stats: None,
        },
        discovery_outcome: Some(discovery_outcome),
        signal_terminated: false,
    })
}

fn non_empty_string(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Magic header identifying binary `.rewind/active-task-order.bin` files.
pub const ACTIVE_TASK_ORDER_MAGIC: &[u8; 8] = b"RWTO0001";
/// Binary protocol version for `.rewind/active-task-order.bin`.
pub const ACTIVE_TASK_ORDER_VERSION: u32 = 1;
/// Relative path under a Gradle project directory for the active task-order file.
pub const ACTIVE_TASK_ORDER_BIN_REL: &str = ".rewind/active-task-order.bin";

static ACTIVE_TASK_ORDER_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Encode `(seed, order)` into the little-endian binary format consumed by Kotlin `RewindTaskOrderService`.
pub fn encode_active_task_order_bin(seed: u64, order: &[String]) -> Vec<u8> {
    let payload_len: usize = order.iter().map(|t| 4 + t.len()).sum();
    let mut buf = Vec::with_capacity(28 + payload_len);
    buf.extend_from_slice(ACTIVE_TASK_ORDER_MAGIC);
    buf.extend_from_slice(&ACTIVE_TASK_ORDER_VERSION.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&seed.to_le_bytes());
    buf.extend_from_slice(&(order.len() as u32).to_le_bytes());
    for task in order {
        let bytes = task.as_bytes();
        buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    buf
}

/// Decode a little-endian `.rewind/active-task-order.bin` payload into `(seed, order)`.
pub fn decode_active_task_order_bin(bytes: &[u8]) -> Result<(u64, Vec<String>)> {
    if bytes.len() < 28 {
        bail!(
            "active-task-order.bin truncated: expected at least 28 bytes, got {}",
            bytes.len()
        );
    }
    if &bytes[0..8] != ACTIVE_TASK_ORDER_MAGIC {
        bail!("invalid active-task-order.bin magic header");
    }
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if version != ACTIVE_TASK_ORDER_VERSION {
        bail!("unsupported active-task-order.bin version {version}");
    }
    let _flags = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let seed = u64::from_le_bytes([
        bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
    ]);
    let task_count = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]) as usize;
    let mut cursor = 28usize;
    let mut order = Vec::with_capacity(task_count.min(1024));
    for _ in 0..task_count {
        if bytes.len().saturating_sub(cursor) < 4 {
            bail!("truncated task length in active-task-order.bin");
        }
        let byte_len = u32::from_le_bytes([
            bytes[cursor],
            bytes[cursor + 1],
            bytes[cursor + 2],
            bytes[cursor + 3],
        ]) as usize;
        cursor += 4;
        if bytes.len().saturating_sub(cursor) < byte_len {
            bail!("truncated task entry in active-task-order.bin");
        }
        let task = std::str::from_utf8(&bytes[cursor..cursor + byte_len])
            .context("invalid UTF-8 task name in active-task-order.bin")?
            .to_string();
        cursor += byte_len;
        order.push(task);
    }
    Ok((seed, order))
}

/// RAII guard that atomically writes `.rewind/active-task-order.bin` and removes it on drop.
pub struct ActiveTaskOrderFileGuard {
    path: PathBuf,
}

static IN_PROCESS_TASK_ORDER_LOCKS: OnceLock<(Mutex<BTreeSet<PathBuf>>, Condvar)> =
    OnceLock::new();

struct InProcessProjectLock {
    canon_project: PathBuf,
}

impl InProcessProjectLock {
    fn acquire(canon_project: PathBuf) -> Self {
        let (mu, cv) = IN_PROCESS_TASK_ORDER_LOCKS
            .get_or_init(|| (Mutex::new(BTreeSet::new()), Condvar::new()));
        let mut held = mu.lock().unwrap_or_else(|e| e.into_inner());
        while held.contains(&canon_project) {
            held = cv.wait(held).unwrap_or_else(|e| e.into_inner());
        }
        held.insert(canon_project.clone());
        Self { canon_project }
    }
}

impl Drop for InProcessProjectLock {
    fn drop(&mut self) {
        if let Some((mu, cv)) = IN_PROCESS_TASK_ORDER_LOCKS.get() {
            let mut held = mu.lock().unwrap_or_else(|e| e.into_inner());
            held.remove(&self.canon_project);
            cv.notify_all();
        }
    }
}

/// Project-scoped interprocess lock serializing task-order control file publication,
/// output cleaning, Gradle execution, report verification, and guard cleanup.
struct ProjectTaskOrderLockGuard {
    #[cfg(unix)]
    _lock_file: fs::File,
    #[cfg(not(unix))]
    lock_path: PathBuf,
    _in_process: InProcessProjectLock,
}

impl ProjectTaskOrderLockGuard {
    fn acquire(project_dir: &Path) -> Result<Self> {
        let canon_project =
            fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
        let in_process = InProcessProjectLock::acquire(canon_project.clone());
        let rewind_dir = canon_project.join(".rewind");
        fs::create_dir_all(&rewind_dir).with_context(|| {
            format!(
                "failed to create lock directory '{}'",
                rewind_dir.display()
            )
        })?;
        let lock_path = rewind_dir.join("active-task-order.lock");

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;

            unsafe extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            const LOCK_EX: i32 = 2;

            let file = fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&lock_path)
                .with_context(|| {
                    format!("failed to open task-order lock file '{}'", lock_path.display())
                })?;
            loop {
                let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
                if rc == 0 {
                    break;
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err).with_context(|| {
                    format!("failed to flock '{}'", lock_path.display())
                });
            }
            Ok(Self {
                _lock_file: file,
                _in_process: in_process,
            })
        }

        #[cfg(not(unix))]
        {
            loop {
                match fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
                {
                    Ok(_) => {
                        return Ok(Self {
                            lock_path,
                            _in_process: in_process,
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!("failed to create task-order lock '{}'", lock_path.display())
                        });
                    }
                }
            }
        }
    }
}

#[cfg(not(unix))]
impl Drop for ProjectTaskOrderLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

impl ActiveTaskOrderFileGuard {
    /// Atomically write `.rewind/active-task-order.bin` under `project_dir`.
    pub fn write(project_dir: &Path, seed: u64, order: &[String]) -> Result<Self> {
        let path = project_dir.join(ACTIVE_TASK_ORDER_BIN_REL);
        let parent = path
            .parent()
            .context("active-task-order.bin path has no parent directory")?;
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create directory '{}' for active-task-order.bin",
                parent.display()
            )
        })?;
        let seq = ACTIVE_TASK_ORDER_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(
            "active-task-order.{}.{}.tmp",
            std::process::id(),
            seq
        ));
        let encoded = encode_active_task_order_bin(seed, order);
        fs::write(&tmp_path, &encoded).with_context(|| {
            format!(
                "failed to write temporary task-order file '{}'",
                tmp_path.display()
            )
        })?;
        if let Err(err) = fs::rename(&tmp_path, &path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err).with_context(|| {
                format!(
                    "failed to rename '{}' to '{}'",
                    tmp_path.display(),
                    path.display()
                )
            });
        }
        Ok(Self { path })
    }

    /// Return the path to `.rewind/active-task-order.bin`.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ActiveTaskOrderFileGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_file(&self.path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                let _ = err;
            }
        }
    }
}

/// Native Copy-on-Write directory cloning backend actually used by [`clone_dir_cow`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CowCloneMethod {
    MacosClonefile,
    LinuxFiclone,
    RecursiveCopy,
}

fn remove_path_if_exists(dst: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(dst) else {
        return Ok(());
    };
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(dst)
            .with_context(|| format!("failed to remove existing directory '{}'", dst.display()))?;
    } else {
        fs::remove_file(dst)
            .with_context(|| format!("failed to remove existing path '{}'", dst.display()))?;
    }
    Ok(())
}

#[allow(dead_code)]
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)
        .with_context(|| format!("failed to create directory '{}'", dst.display()))?;
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(src)
        .with_context(|| format!("failed to read directory '{}'", src.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("failed to iterate directory '{}'", src.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let ftype = entry
            .file_type()
            .with_context(|| format!("failed to stat '{}'", src_path.display()))?;
        if ftype.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if ftype.is_symlink() {
            let target = fs::read_link(&src_path)
                .with_context(|| format!("failed to read symlink '{}'", src_path.display()))?;
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target, &dst_path).with_context(|| {
                    format!(
                        "failed to create symlink '{}' -> '{}'",
                        dst_path.display(),
                        target.display()
                    )
                })?;
            }
            #[cfg(not(unix))]
            {
                if src_path.is_dir() {
                    copy_dir_recursive(&src_path, &dst_path)?;
                } else if src_path.is_file() {
                    fs::copy(&src_path, &dst_path)?;
                }
            }
        } else if ftype.is_file() {
            fs::copy(&src_path, &dst_path).with_context(|| {
                format!(
                    "failed to copy '{}' to '{}'",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn clone_dir_linux_ficlone_inner(
    src: &Path,
    dst: &Path,
    regular_files: &mut usize,
    reflinked_files: &mut usize,
) -> Result<()> {
    use std::os::unix::io::AsRawFd;

    unsafe extern "C" {
        fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
    }
    const FICLONE: std::ffi::c_ulong = 0x4004_9409;

    fs::create_dir_all(dst)
        .with_context(|| format!("failed to create directory '{}'", dst.display()))?;
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(src)
        .with_context(|| format!("failed to read directory '{}'", src.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("failed to iterate directory '{}'", src.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let ftype = entry
            .file_type()
            .with_context(|| format!("failed to stat '{}'", src_path.display()))?;
        if ftype.is_dir() {
            clone_dir_linux_ficlone_inner(&src_path, &dst_path, regular_files, reflinked_files)?;
        } else if ftype.is_symlink() {
            let target = fs::read_link(&src_path)
                .with_context(|| format!("failed to read symlink '{}'", src_path.display()))?;
            std::os::unix::fs::symlink(&target, &dst_path).with_context(|| {
                format!(
                    "failed to create symlink '{}' -> '{}'",
                    dst_path.display(),
                    target.display()
                )
            })?;
        } else if ftype.is_file() {
            *regular_files += 1;
            let src_file = fs::File::open(&src_path)
                .with_context(|| format!("failed to open '{}'", src_path.display()))?;
            let dst_file = fs::File::create(&dst_path)
                .with_context(|| format!("failed to create '{}'", dst_path.display()))?;
            let rc = unsafe { ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };
            if rc == 0 {
                *reflinked_files += 1;
                if let Ok(meta) = src_file.metadata() {
                    let _ = dst_file.set_permissions(meta.permissions());
                }
            } else {
                drop(dst_file);
                drop(src_file);
                fs::copy(&src_path, &dst_path).with_context(|| {
                    format!(
                        "failed to copy '{}' to '{}'",
                        src_path.display(),
                        dst_path.display()
                    )
                })?;
            }
        }
    }
    Ok(())
}

fn check_cow_path_overlap(src_canon: &Path, candidate: &Path, src: &Path, dst: &Path) -> Result<()> {
    if candidate == src_canon {
        bail!(
            "source and destination directories must differ ('{}' vs '{}')",
            src.display(),
            dst.display()
        );
    }
    if candidate.starts_with(src_canon) {
        bail!(
            "destination directory '{}' cannot be inside source directory '{}'",
            dst.display(),
            src.display()
        );
    }
    if src_canon.starts_with(candidate) {
        bail!(
            "destination directory '{}' cannot be an ancestor of source directory '{}'",
            dst.display(),
            src.display()
        );
    }
    Ok(())
}

fn resolve_abs_via_nearest_ancestor(abs: &Path) -> Result<(PathBuf, Option<PathBuf>)> {
    use std::path::Component;

    let mut cur = abs.to_path_buf();
    for _ in 0..=64 {
        let mut symlink_target = None;
        let comps: Vec<Component<'_>> = cur.components().collect();
        if comps.is_empty() {
            bail!("empty destination path cannot be resolved");
        }
        let direct_is_symlink = fs::symlink_metadata(&cur)
            .is_ok_and(|meta| meta.file_type().is_symlink());
        if direct_is_symlink {
            if let Ok(canon_target) = fs::canonicalize(&cur) {
                symlink_target = Some(canon_target);
            }
        }

        let max_k = if direct_is_symlink && matches!(comps.last(), Some(Component::Normal(_))) {
            comps.len() - 1
        } else {
            comps.len()
        };

        let mut matched: Option<(usize, PathBuf)> = None;
        for k in (1..=max_k).rev() {
            let prefix: PathBuf = comps[..k].iter().collect();
            if let Ok(canon) = fs::canonicalize(&prefix) {
                matched = Some((k, canon));
                break;
            }
        }
        let Some((k, base_canon)) = matched else {
            bail!(
                "no existing ancestor directory found for '{}'",
                abs.display()
            );
        };

        let tail = &comps[k..];
        let tail_has_parent = tail.iter().any(|c| matches!(c, Component::ParentDir));
        let mut resolved = base_canon;
        let mut root_depth = 0usize;
        for comp in resolved.components() {
            if matches!(comp, Component::Prefix(_) | Component::RootDir) {
                root_depth += 1;
            }
        }
        for comp in tail {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    if resolved.components().count() > root_depth {
                        resolved.pop();
                    }
                }
                Component::Normal(part) => resolved.push(part),
                Component::Prefix(p) => resolved.push(p.as_os_str()),
                Component::RootDir => resolved.push(comp.as_os_str()),
            }
        }

        if resolved == cur || !tail_has_parent {
            if symlink_target.is_none() {
                if let Ok(final_canon) = fs::canonicalize(&resolved) {
                    resolved = final_canon;
                }
            }
            return Ok((resolved, symlink_target));
        }
        cur = resolved;
    }
    bail!(
        "too many symlink/parent traversals resolving '{}'",
        abs.display()
    )
}

/// Canonicalize `src` and resolve `dst` via its nearest existing ancestor, rejecting equal paths
/// and ancestor/descendant overlaps in either direction before any destination removal occurs.
pub(crate) fn validate_and_resolve_cow_clone_paths(
    src: &Path,
    dst: &Path,
) -> Result<(PathBuf, PathBuf)> {
    let src_canon = fs::canonicalize(src)
        .with_context(|| format!("source directory '{}' does not exist", src.display()))?;
    if !src_canon.is_dir() {
        bail!("source directory '{}' does not exist", src.display());
    }
    if dst.as_os_str().is_empty() {
        bail!("destination directory path cannot be empty");
    }
    let abs_dst = if dst.is_absolute() {
        dst.to_path_buf()
    } else {
        std::env::current_dir()
            .with_context(|| {
                format!(
                    "failed to resolve current directory for '{}'",
                    dst.display()
                )
            })?
            .join(dst)
    };
    let (dst_resolved, symlink_target) = resolve_abs_via_nearest_ancestor(&abs_dst)?;
    check_cow_path_overlap(&src_canon, &dst_resolved, src, dst)?;
    if let Some(ref target_canon) = symlink_target {
        check_cow_path_overlap(&src_canon, target_canon, src, dst)?;
    }
    Ok((src_canon, dst_resolved))
}

fn validate_project_restore_destination_impl(
    project_root: &Path,
    rel_dst: &Path,
    enforce_gradle_ownership: bool,
) -> Result<PathBuf> {
    use std::path::Component;

    let root_canon = fs::canonicalize(project_root).with_context(|| {
        format!(
            "project root '{}' does not exist",
            project_root.display()
        )
    })?;
    if !root_canon.is_dir() {
        bail!("project root '{}' is not a directory", project_root.display());
    }
    if enforce_gradle_ownership && !is_real_gradle_project_dir(&root_canon) {
        bail!(
            "refusing snapshot restore into '{}': not a real Gradle project (expected settings.gradle[.kts] or build.gradle[.kts])",
            project_root.display()
        );
    }

    let mut clean_parts: Vec<&str> = Vec::new();
    for comp in rel_dst.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_str().ok_or_else(|| {
                    anyhow::anyhow!(
                        "snapshot destination '{}' contains non-UTF-8 path component",
                        rel_dst.display()
                    )
                })?;
                if s.is_empty() || s == "." || s == ".." || s.contains(['/', '\\', '\0']) {
                    bail!(
                        "invalid snapshot destination path component '{}' in '{}'",
                        s,
                        rel_dst.display()
                    );
                }
                clean_parts.push(s);
            }
            _ => {
                bail!(
                    "snapshot destination '{}' must be a clean relative path",
                    rel_dst.display()
                );
            }
        }
    }
    if clean_parts.is_empty() {
        bail!("snapshot destination relative path cannot be empty");
    }
    if clean_parts.len() == 1 {
        if clean_parts[0] != "build" && clean_parts[0] != ".gradle" {
            bail!(
                "snapshot destination '{}' must end in 'build' (or be '.gradle')",
                rel_dst.display()
            );
        }
    } else {
        if clean_parts.last() != Some(&"build") {
            bail!(
                "subproject snapshot destination '{}' must end in 'build'",
                rel_dst.display()
            );
        }
        if clean_parts[..clean_parts.len() - 1]
            .iter()
            .any(|seg| is_skipped_build_traversal_dir(OsStr::new(seg)))
        {
            bail!(
                "subproject snapshot destination '{}' traverses a protected directory",
                rel_dst.display()
            );
        }
    }

    let mut cur = root_canon.clone();
    for (idx, part) in clean_parts.iter().enumerate() {
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(
                        "refusing snapshot operation through symlink '{}'",
                        cur.display()
                    );
                }
                if !meta.is_dir() {
                    if idx + 1 < clean_parts.len() {
                        bail!(
                            "snapshot destination ancestor '{}' is not a directory",
                            cur.display()
                        );
                    }
                    bail!(
                        "snapshot destination '{}' exists and is not a directory",
                        cur.display()
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to inspect snapshot destination '{}'", cur.display())
                });
            }
        }
    }

    let candidate = root_canon.join(rel_dst);
    let (dst_resolved, symlink_target) = resolve_abs_via_nearest_ancestor(&candidate)?;
    if symlink_target.is_some() {
        bail!(
            "refusing snapshot operation on symlink destination '{}'",
            candidate.display()
        );
    }
    if dst_resolved == root_canon || !dst_resolved.starts_with(&root_canon) {
        bail!(
            "snapshot destination '{}' escapes project root '{}'",
            dst_resolved.display(),
            root_canon.display()
        );
    }
    if enforce_gradle_ownership && clean_parts.len() >= 2 {
        let owner_dir = dst_resolved.parent().ok_or_else(|| {
            anyhow::anyhow!(
                "subproject snapshot destination '{}' has no owning directory",
                rel_dst.display()
            )
        })?;
        if !can_clean_gradle_build_dir(owner_dir, false) {
            bail!(
                "refusing subproject snapshot destination '{}': owning directory '{}' is not a Gradle subproject or buildSrc",
                rel_dst.display(),
                owner_dir.display()
            );
        }
    }
    Ok(dst_resolved)
}

/// Validate a project-relative snapshot destination under `project_root`:
/// requires `project_root` to be a real Gradle project, rejects non-normal components,
/// rejects any symlink component (ancestor or leaf) at or below canonical `project_root`,
/// verifies strict containment inside canonical `project_root`, and unconditionally enforces
/// subproject / `buildSrc` ownership on nested `*/build` destinations.
pub(crate) fn validate_project_restore_destination(
    project_root: &Path,
    rel_dst: &Path,
) -> Result<PathBuf> {
    validate_project_restore_destination_impl(project_root, rel_dst, true)
}

fn validate_and_resolve_cow_paths_within(
    src: &Path,
    root: &Path,
    rel_dst: &Path,
    enforce_gradle_ownership: bool,
) -> Result<(PathBuf, PathBuf)> {
    let src_canon = fs::canonicalize(src)
        .with_context(|| format!("source directory '{}' does not exist", src.display()))?;
    if !src_canon.is_dir() {
        bail!("source directory '{}' does not exist", src.display());
    }
    let dst_resolved =
        validate_project_restore_destination_impl(root, rel_dst, enforce_gradle_ownership)?;
    check_cow_path_overlap(&src_canon, &dst_resolved, src, &dst_resolved)?;
    Ok((src_canon, dst_resolved))
}

/// Canonicalize `src` and validate `rel_dst` strictly inside `project_root` without symlink ancestors,
/// source/destination overlap, or unowned subproject destinations.
pub(crate) fn validate_and_resolve_cow_restore_paths(
    src: &Path,
    project_root: &Path,
    rel_dst: &Path,
) -> Result<(PathBuf, PathBuf)> {
    validate_and_resolve_cow_paths_within(src, project_root, rel_dst, true)
}

/// Canonicalize `src` and validate `rel_dst` strictly inside snapshot cache `snapshot_root`
/// (path-safety and non-overlap checks without requiring Gradle markers inside the cache slot).
pub(crate) fn validate_and_resolve_cow_snapshot_store_paths(
    src: &Path,
    snapshot_root: &Path,
    rel_dst: &Path,
) -> Result<(PathBuf, PathBuf)> {
    validate_and_resolve_cow_paths_within(src, snapshot_root, rel_dst, false)
}

/// Clone directory `src` to `dst` using native Copy-on-Write (`clonefile(2)` on macOS,
/// `ioctl(FICLONE)` on Linux) with safe recursive-copy fallback.
pub fn clone_dir_cow(src: &Path, dst: &Path) -> Result<CowCloneMethod> {
    let (src_clean, dst_clean) = validate_and_resolve_cow_clone_paths(src, dst)?;

    remove_path_if_exists(&dst_clean)?;
    if let Some(parent) = dst_clean.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create parent directory '{}'", parent.display())
            })?;
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::ffi::{c_char, CString};
        use std::os::unix::ffi::OsStrExt;

        unsafe extern "C" {
            fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> i32;
        }

        if let (Ok(c_src), Ok(c_dst)) = (
            CString::new(src_clean.as_os_str().as_bytes()),
            CString::new(dst_clean.as_os_str().as_bytes()),
        ) {
            let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
            if rc == 0 {
                return Ok(CowCloneMethod::MacosClonefile);
            }
        }
        let _ = remove_path_if_exists(&dst_clean);
        copy_dir_recursive(&src_clean, &dst_clean)?;
        return Ok(CowCloneMethod::RecursiveCopy);
    }

    #[cfg(target_os = "linux")]
    {
        let mut regular_files = 0usize;
        let mut reflinked_files = 0usize;
        clone_dir_linux_ficlone_inner(
            &src_clean,
            &dst_clean,
            &mut regular_files,
            &mut reflinked_files,
        )?;
        if regular_files == 0 || reflinked_files > 0 {
            return Ok(CowCloneMethod::LinuxFiclone);
        }
        return Ok(CowCloneMethod::RecursiveCopy);
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        copy_dir_recursive(&src_clean, &dst_clean)?;
        Ok(CowCloneMethod::RecursiveCopy)
    }
}

/// Format the `-Prewind.swapTaskPair=TaskA,TaskB` Gradle property argument.
pub fn swap_task_pair(task_a: &str, task_b: &str) -> String {
    format!("-Prewind.swapTaskPair={task_a},{task_b}")
}

/// Execution options for [`execute_gradle_with_task_control_options`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TaskControlOptions {
    pub no_daemon: bool,
    pub configuration_cache: Option<bool>,
}

fn combined_output_contains_any(stdout: &[u8], stderr: &[u8], patterns: &[&str]) -> bool {
    let out = String::from_utf8_lossy(stdout);
    let err = String::from_utf8_lossy(stderr);
    patterns
        .iter()
        .any(|pat| out.contains(pat) || err.contains(pat))
}

fn looks_like_daemon_crash(stdout: &[u8], stderr: &[u8]) -> bool {
    combined_output_contains_any(
        stdout,
        stderr,
        &[
            "Gradle build daemon disappeared",
            "DaemonDisappearedException",
            "Could not dispatch a message to the daemon",
            "Unable to establish loopback connection",
        ],
    )
}

fn looks_like_config_cache_incompatibility(stdout: &[u8], stderr: &[u8]) -> bool {
    combined_output_contains_any(
        stdout,
        stderr,
        &[
            "Configuration cache problems found in this build",
            "ConfigurationCacheProblemsException",
            "configuration cache cannot be reused",
        ],
    )
}

fn has_max_workers_arg(gradle_args: &[String]) -> bool {
    gradle_args
        .iter()
        .any(|a| a == "--max-workers" || a.starts_with("--max-workers="))
}

fn has_gradle_marker_entry(dir: &Path) -> Result<bool> {
    for marker in [
        "settings.gradle.kts",
        "settings.gradle",
        "build.gradle.kts",
        "build.gradle",
    ] {
        let candidate = dir.join(marker);
        match fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.is_file() || meta.file_type().is_symlink() => return Ok(true),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to inspect Gradle marker '{}'", candidate.display())
                });
            }
        }
    }
    Ok(false)
}

fn has_nested_gradle_project_marker_recursive(root: &Path) -> Result<bool> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).with_context(|| {
            format!(
                "failed to read directory '{}' while inspecting build dir",
                dir.display()
            )
        })?;
        for entry_res in entries {
            let entry = entry_res.with_context(|| {
                format!("failed to read directory entry in '{}'", dir.display())
            })?;
            let ft = entry.file_type().with_context(|| {
                format!(
                    "failed to inspect file type of '{}'",
                    entry.path().display()
                )
            })?;
            if entry.file_name() == OsStr::new("src") && (ft.is_dir() || ft.is_symlink()) {
                return Ok(true);
            }
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let sub = entry.path();
            if has_gradle_marker_entry(&sub)? {
                return Ok(true);
            }
            stack.push(sub);
        }
    }
    Ok(false)
}

/// Returns true when a directory name should never be traversed when searching for Gradle
/// build output directories (`src`, `.git`, `.gradle`, `.rewind`, `.rewind-rt`, `node_modules`,
/// `target`).
pub(crate) fn is_skipped_build_traversal_dir(name: &OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(".git" | ".gradle" | ".rewind" | ".rewind-rt" | "node_modules" | "target" | "src")
    )
}

/// Returns true when `dir` is allowed to have a direct `build/` output directory cleaned or
/// snapshotted (root project, `buildSrc`, or a directory with Gradle build/settings scripts).
pub(crate) fn can_clean_gradle_build_dir(dir: &Path, is_root: bool) -> bool {
    is_root
        || dir.file_name() == Some(OsStr::new("buildSrc"))
        || is_real_gradle_project_dir(dir)
}

/// Fail-closed check for whether `build_dir` is protected (`settings.gradle[.kts]`,
/// `build.gradle[.kts]`, `src/`, nested Gradle projects/source dirs at any depth, symlink/non-dir,
/// or any filesystem inspection error).
pub(crate) fn try_is_protected_build_dir(build_dir: &Path) -> Result<bool> {
    match fs::symlink_metadata(build_dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to inspect build dir '{}'", build_dir.display()));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => return Ok(true),
        Ok(_) => {}
    }
    if has_gradle_marker_entry(build_dir)? {
        return Ok(true);
    }
    has_nested_gradle_project_marker_recursive(build_dir)
}

/// Returns true when a `build/` directory itself looks like a Gradle included build or contains
/// source code (`settings.gradle[.kts]`, `build.gradle[.kts]`, `src/`, or nested subprojects).
/// Fails closed (`true`) on inspection errors.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_protected_build_dir(build_dir: &Path) -> bool {
    try_is_protected_build_dir(build_dir).unwrap_or(true)
}

fn clean_gradle_build_dirs_inner(dir: &Path, is_root: bool, removed: &mut usize) -> Result<()> {
    let can_clean_build_here = can_clean_gradle_build_dir(dir, is_root);
    let entries = fs::read_dir(dir).with_context(|| {
        format!(
            "failed to read directory '{}' while cleaning build dirs",
            dir.display()
        )
    })?;
    for entry in entries {
        let entry = entry.with_context(|| {
            format!("failed to read directory entry in '{}'", dir.display())
        })?;
        let ft = entry.file_type().with_context(|| {
            format!(
                "failed to inspect file type of '{}'",
                entry.path().display()
            )
        })?;
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if name == OsStr::new("build") {
            let path = entry.path();
            if can_clean_build_here && !try_is_protected_build_dir(&path)? {
                fs::remove_dir_all(&path)
                    .with_context(|| format!("failed to clean build dir '{}'", path.display()))?;
                *removed += 1;
                continue;
            }
            // Included builds, source-bearing `build/` dirs, and non-Gradle `build/` dirs are
            // never deleted wholesale; descend cleanly to clean only safe nested `**/build` dirs.
            clean_gradle_build_dirs_inner(&path, false, removed)?;
            continue;
        }
        if is_skipped_build_traversal_dir(&name) {
            continue;
        }
        clean_gradle_build_dirs_inner(&entry.path(), false, removed)?;
    }
    Ok(())
}

/// Recursively remove `<project_dir>/build`, `buildSrc/build`, and Gradle subproject `**/build`
/// directories (only when `<dir>` is root, `buildSrc`, or directly contains a Gradle build/settings
/// file, and skipping `src`, `.git`, `.gradle`, `.rewind`, `.rewind-rt`, `node_modules`, `target`,
/// and directory symlinks) so stale outputs from a prior task order cannot leak into the next run
/// while source packages named `build` are never touched.
pub(crate) fn clean_all_gradle_build_dirs(project_dir: &Path) -> Result<usize> {
    if !project_dir.is_dir() {
        return Ok(0);
    }
    if !is_real_gradle_project_dir(project_dir) {
        bail!(
            "refusing to clean build directories outside a real Gradle project ('{}' lacks settings.gradle[.kts] or build.gradle[.kts])",
            project_dir.display()
        );
    }
    let mut removed = 0usize;
    clean_gradle_build_dirs_inner(project_dir, true, &mut removed)?;
    Ok(removed)
}

/// Captures an existing file's bytes before `clean_all_gradle_build_dirs` or Gradle execution
/// cleans `build/`, and restores it on drop if the file was removed.
pub struct PreservedFileGuard {
    path: PathBuf,
    bytes: Vec<u8>,
    armed: bool,
}

impl PreservedFileGuard {
    /// Capture `path` if it currently exists as a regular file.
    pub fn capture(path: &Path) -> Option<Self> {
        let bytes = fs::read(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            bytes,
            armed: true,
        })
    }

    /// Disarm restoration when a caller intentionally overwrote `path`.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PreservedFileGuard {
    fn drop(&mut self) {
        if !self.armed || self.path.exists() {
            return;
        }
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let _ = fs::write(&self.path, &self.bytes);
    }
}

pub(crate) fn is_real_gradle_project_dir(project_dir: &Path) -> bool {
    project_dir.join("settings.gradle.kts").is_file()
        || project_dir.join("settings.gradle").is_file()
        || project_dir.join("build.gradle.kts").is_file()
        || project_dir.join("build.gradle").is_file()
}

pub(crate) fn validate_real_gradle_project_dir(project_dir: &Path) -> Result<PathBuf> {
    if !project_dir.is_dir() {
        bail!(
            "Gradle project_dir '{}' does not exist",
            project_dir.display()
        );
    }
    if !is_real_gradle_project_dir(project_dir) {
        bail!(
            "project_dir '{}' is not a real Gradle project (expected settings.gradle[.kts] or build.gradle[.kts])",
            project_dir.display()
        );
    }
    resolve_gradlew(project_dir)
}

/// Execute Gradle with explicit task-control options, warm-daemon default, binary
/// `.rewind/active-task-order.bin` guard, optional Configuration Cache control mode,
/// and automatic fallback retries on daemon crashes or Configuration Cache problems.
#[allow(clippy::too_many_arguments)]
pub fn execute_gradle_with_task_control_options(
    project_dir: &Path,
    gradlew: &Path,
    tasks: &[String],
    gradle_args: &[String],
    output_files: &[String],
    explicit_order: Option<&[String]>,
    task_order_seed: Option<u64>,
    swap_pair: Option<(&str, &str)>,
    opts: TaskControlOptions,
) -> Result<TaskOrderEval> {
    execute_gradle_with_task_control_roots(
        project_dir,
        gradlew,
        tasks,
        gradle_args,
        output_files,
        explicit_order,
        task_order_seed,
        swap_pair,
        opts,
        &InitScriptLookupRoots::from_env(),
    )
    .map(|(eval, _)| eval)
}

/// [`execute_gradle_with_task_control_options`] also returning the effective Configuration Cache
/// mode (`Some(true)` if CC ran, `Some(false)` if CC was disabled or fell back to `--no-configuration-cache`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_gradle_with_task_control_options_with_cc(
    project_dir: &Path,
    gradlew: &Path,
    tasks: &[String],
    gradle_args: &[String],
    output_files: &[String],
    explicit_order: Option<&[String]>,
    task_order_seed: Option<u64>,
    swap_pair: Option<(&str, &str)>,
    opts: TaskControlOptions,
) -> Result<(TaskOrderEval, Option<bool>)> {
    execute_gradle_with_task_control_roots(
        project_dir,
        gradlew,
        tasks,
        gradle_args,
        output_files,
        explicit_order,
        task_order_seed,
        swap_pair,
        opts,
        &InitScriptLookupRoots::from_env(),
    )
}

/// [`execute_gradle_with_task_control_options`] with explicit init-script lookup roots.
#[allow(clippy::too_many_arguments)]
fn execute_gradle_with_task_control_roots(
    project_dir: &Path,
    gradlew: &Path,
    tasks: &[String],
    gradle_args: &[String],
    output_files: &[String],
    explicit_order: Option<&[String]>,
    task_order_seed: Option<u64>,
    swap_pair: Option<(&str, &str)>,
    opts: TaskControlOptions,
    roots: &InitScriptLookupRoots,
) -> Result<(TaskOrderEval, Option<bool>)> {
    let _project_lock = ProjectTaskOrderLockGuard::acquire(project_dir)?;
    // Same plugin provisioning as check-build: a real Gradle project that does not apply
    // dev.rewind.jvm gets the rewind init script, or -Prewind.taskOrder would be ignored.
    let injected_init = auto_rewind_init_script_with(project_dir, gradle_args, roots);
    let explicit_non_empty = explicit_order.filter(|o| !o.is_empty());
    let effective_order = explicit_non_empty.unwrap_or(tasks);
    let _order_guard = if !effective_order.is_empty() {
        Some(ActiveTaskOrderFileGuard::write(
            project_dir,
            task_order_seed.unwrap_or(0),
            effective_order,
        )?)
    } else {
        None
    };

    let use_no_daemon = opts.no_daemon
        || gradle_args.iter().any(|a| a == "--no-daemon")
        || env_is_truthy("REWIND_BISECT_NO_DAEMON");
    let is_real_gradle_project = is_real_gradle_project_dir(project_dir);
    let has_no_cc_flag = gradle_args.iter().any(|a| a == "--no-configuration-cache");
    let use_cc_mode = !has_no_cc_flag
        && opts.configuration_cache != Some(false)
        && explicit_non_empty.is_some()
        && swap_pair.is_none()
        && (opts.configuration_cache == Some(true)
            || gradle_args.iter().any(|a| a == "--configuration-cache")
            || (opts.configuration_cache.is_none() && is_real_gradle_project));
    // On a real Gradle project the executed order is read back afterwards; drop any previous
    // run's record immediately before every Gradle attempt (including daemon-crash and CC-fallback
    // retries) so a stale report cannot stand in for the retry.
    let verify_order = explicit_non_empty.filter(|_| is_real_gradle_project && swap_pair.is_none());

    let run_once = |cc_mode: bool, no_daemon_flag: bool, force_no_cc: bool| -> Result<std::process::Output> {
        // Always clean stale outputs across root, buildSrc, and all subprojects before spawning
        // Gradle (including CC mode, where Configuration Cache hits bypass taskGraph.whenReady),
        // but only inside a validated real Gradle project directory.
        if is_real_gradle_project {
            validate_real_gradle_project_dir(project_dir)?;
            clean_all_gradle_build_dirs(project_dir)?;
        }
        if verify_order.is_some() {
            clear_stale_task_order_report(project_dir)?;
        }

        let mut cmd = Command::new(gradlew);
        cmd.current_dir(project_dir);
        if let Some(script) = &injected_init {
            cmd.arg("-I").arg(script);
        }
        if cc_mode {
            let order = explicit_non_empty.unwrap_or(tasks);
            let mut sorted_tasks = order.to_vec();
            sorted_tasks.sort();
            cmd.args(&sorted_tasks);
            cmd.arg("-Prewind.taskOrderControl=true");
            if !gradle_args.iter().any(|a| a == "--configuration-cache") {
                cmd.arg("--configuration-cache");
            }
            if !has_max_workers_arg(gradle_args) {
                cmd.arg(format!("--max-workers={}", order.len().clamp(2, 16)));
            }
        } else {
            if let Some(order) = explicit_non_empty {
                cmd.args(order);
                cmd.arg(format!("-Prewind.taskOrder={}", order.join(",")));
            } else {
                cmd.args(tasks);
            }
            if !has_max_workers_arg(gradle_args) {
                cmd.arg("--max-workers=2");
            }
            // Delete outputs left by an earlier run so a missing dependency cannot pass on them.
            if !gradle_args
                .iter()
                .any(|a| a.starts_with("-Prewind.cleanStaleOutputs"))
            {
                cmd.arg("-Prewind.cleanStaleOutputs=true");
            }
        }

        if let Some(seed) = task_order_seed {
            cmd.arg(format!("-Prewind.taskOrderSeed={seed}"));
        }
        if let Some((a, b)) = swap_pair {
            cmd.arg(swap_task_pair(a, b));
        }
        cmd.arg("--rerun-tasks");
        if !gradle_args
            .iter()
            .any(|a| a == "--build-cache" || a == "--no-build-cache")
        {
            cmd.arg("--no-build-cache");
        }
        if no_daemon_flag && !gradle_args.iter().any(|a| a == "--no-daemon") {
            cmd.arg("--no-daemon");
        }
        if force_no_cc && !has_no_cc_flag {
            cmd.arg("--no-configuration-cache");
        }
        for arg in gradle_args {
            if force_no_cc && arg == "--configuration-cache" {
                continue;
            }
            cmd.arg(arg);
        }

        cmd.output().with_context(|| {
            format!(
                "failed to execute {} in {}",
                gradlew.display(),
                project_dir.display()
            )
        })
    };

    let force_no_cc_initial = opts.configuration_cache == Some(false) || has_no_cc_flag;
    let mut effective_no_daemon = use_no_daemon;
    let mut effective_cc_mode = use_cc_mode;
    let signal_tasks = verify_order.unwrap_or(tasks);
    let mut output = run_once(use_cc_mode, effective_no_daemon, force_no_cc_initial)?;
    check_gradle_signal_termination(output.status, signal_tasks, &output.stdout, &output.stderr)?;
    if !output.status.success()
        && !effective_no_daemon
        && looks_like_daemon_crash(&output.stdout, &output.stderr)
    {
        effective_no_daemon = true;
        output = run_once(use_cc_mode, true, force_no_cc_initial)?;
        check_gradle_signal_termination(
            output.status,
            signal_tasks,
            &output.stdout,
            &output.stderr,
        )?;
    }
    if !output.status.success()
        && effective_cc_mode
        && looks_like_config_cache_incompatibility(&output.stdout, &output.stderr)
    {
        effective_cc_mode = false;
        output = run_once(false, effective_no_daemon, true)?;
        check_gradle_signal_termination(
            output.status,
            signal_tasks,
            &output.stdout,
            &output.stderr,
        )?;
        if !output.status.success()
            && !effective_no_daemon
            && looks_like_daemon_crash(&output.stdout, &output.stderr)
        {
            output = run_once(false, true, true)?;
            check_gradle_signal_termination(
                output.status,
                signal_tasks,
                &output.stdout,
                &output.stderr,
            )?;
        }
    }

    let passed = output.status.success();
    if let Some(order) = verify_order {
        verify_executed_task_order(project_dir, order, passed)?;
    }
    let output_hashes = hash_output_files(project_dir, output_files)?;
    let excerpt = if !passed {
        build_error_excerpt(&output.stdout, &output.stderr)
    } else {
        String::new()
    };

    Ok((
        TaskOrderEval {
            passed,
            output_hashes,
            excerpt,
        },
        Some(effective_cc_mode),
    ))
}

/// `build/reports/rewind/task-order.txt`, written by the rewind plugin for every ordered run.
#[cfg(test)]
const TASK_ORDER_REPORT_REL: &str = "build/reports/rewind/task-order.txt";
const TASK_ORDER_REPORT_COMPONENTS: [&str; 4] = ["build", "reports", "rewind", "task-order.txt"];

/// Validate every ancestor component of `build/reports/rewind/task-order.txt` against canonical
/// `project_dir`, rejecting symlink ancestors or a symlink report leaf before removing/reading.
/// Returns `Ok(None)` if any component along the path does not exist yet.
fn validate_task_order_report_path(project_dir: &Path) -> Result<Option<PathBuf>> {
    let root_canon = fs::canonicalize(project_dir).with_context(|| {
        format!(
            "Gradle project_dir '{}' does not exist",
            project_dir.display()
        )
    })?;
    if !root_canon.is_dir() {
        bail!(
            "Gradle project_dir '{}' is not a directory",
            project_dir.display()
        );
    }

    let mut cur = root_canon.clone();
    for (idx, part) in TASK_ORDER_REPORT_COMPONENTS.iter().enumerate() {
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(
                        "refusing task-order report operation through symlink '{}'",
                        cur.display()
                    );
                }
                if idx + 1 < TASK_ORDER_REPORT_COMPONENTS.len() && !meta.is_dir() {
                    bail!(
                        "task-order report ancestor '{}' is not a directory",
                        cur.display()
                    );
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to inspect task-order report path '{}'", cur.display())
                });
            }
        }
    }

    let parent = cur.parent().ok_or_else(|| {
        anyhow::anyhow!("task-order report path '{}' has no parent", cur.display())
    })?;
    let parent_canon = fs::canonicalize(parent).with_context(|| {
        format!(
            "failed to canonicalize task-order report directory '{}'",
            parent.display()
        )
    })?;
    if !parent_canon.starts_with(&root_canon) || !cur.starts_with(&root_canon) {
        bail!(
            "task-order report '{}' escapes project root '{}'",
            cur.display(),
            root_canon.display()
        );
    }
    Ok(Some(cur))
}

fn clear_stale_task_order_report(project_dir: &Path) -> Result<()> {
    let Some(report_path) = validate_task_order_report_path(project_dir)? else {
        return Ok(());
    };
    match fs::remove_file(&report_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| {
            format!(
                "failed to remove stale task-order report '{}'",
                report_path.display()
            )
        }),
    }
}

/// An explicit-order run executed the requested tasks in another order: its pass/fail result says
/// nothing about the requested order (inconclusive, never evidence for or against it).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OrderNotEnforced {
    pub requested: Vec<String>,
    pub executed: Vec<String>,
    pub passed: bool,
}

impl std::fmt::Display for OrderNotEnforced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let executed_display = if self.executed.is_empty() {
            "<none>".to_string()
        } else {
            self.executed.join(" ")
        };
        write!(
            f,
            "order_not_enforced: requested task order {} but Gradle executed {} (build/reports/rewind/task-order.txt; build {}). The result says nothing about the requested order, so it is inconclusive. Re-run with `--gradle-arg=--no-configuration-cache` or check the rewind plugin's order gate.",
            self.requested.join(" "),
            executed_display,
            if self.passed { "passed" } else { "failed" }
        )
    }
}

impl std::error::Error for OrderNotEnforced {}

/// An explicit-order run on a real Gradle project wrote no `task-order.txt`: the rewind plugin was
/// not active, so the requested order was neither enforced nor observed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OrderNotVerified {
    pub requested: Vec<String>,
    pub passed: bool,
}

impl std::fmt::Display for OrderNotVerified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "not_verified: the run of task order {} (build {}) wrote no build/reports/rewind/task-order.txt, so the dev.rewind.jvm plugin was not active and the order was neither enforced nor observed. Apply the plugin, or pass `--gradle-arg=-I --gradle-arg=<rewind-init.gradle.kts>` (see `rewind setup gradle`).",
            self.requested.join(" "),
            if self.passed { "passed" } else { "failed" }
        )
    }
}

impl std::error::Error for OrderNotVerified {}

/// A Gradle build invocation was terminated by an OS signal (`ExitStatus::code() == None`)
/// rather than exiting normally with a build failure or pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GradleSignalTerminated {
    pub tasks: Vec<String>,
    pub signal: Option<i32>,
    pub excerpt: String,
}

impl GradleSignalTerminated {
    pub fn summary(&self) -> String {
        let sig_desc = self
            .signal
            .map(|s| format!("signal {s}"))
            .unwrap_or_else(|| "an OS signal".to_string());
        if self.excerpt.trim().is_empty() {
            format!(
                "Gradle execution of [{}] was terminated by {sig_desc} (inconclusive).",
                self.tasks.join(", ")
            )
        } else {
            format!(
                "Gradle execution of [{}] was terminated by {sig_desc} (inconclusive): {}",
                self.tasks.join(", "),
                self.excerpt.trim()
            )
        }
    }
}

impl std::fmt::Display for GradleSignalTerminated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary())
    }
}

impl std::error::Error for GradleSignalTerminated {}

fn check_gradle_signal_termination(
    status: std::process::ExitStatus,
    tasks: &[String],
    stdout: &[u8],
    stderr: &[u8],
) -> Result<()> {
    if status.code().is_none() {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal: Option<i32> = None;
        return Err(GradleSignalTerminated {
            tasks: tasks.to_vec(),
            signal,
            excerpt: build_error_excerpt(stdout, stderr),
        }
        .into());
    }
    Ok(())
}

fn build_signal_inconclusive_bisect_report(
    norm_pass: Vec<String>,
    norm_fail: Vec<String>,
    interpolation_steps: usize,
    runs_executed: usize,
    cache_hits: usize,
    sig_err: &GradleSignalTerminated,
) -> BisectTasksReport {
    BisectTasksReport {
        status: "inconclusive".to_string(),
        passing_order: norm_pass,
        failing_order: norm_fail,
        interpolation_steps,
        transition_index: None,
        minimal_subset: Vec::new(),
        critical_pass_order: Vec::new(),
        critical_fail_order: Vec::new(),
        critical_pair: None,
        runs_executed,
        cache_hits,
        truncated_by_budget: false,
        failure_excerpt: None,
        divergent_output_paths: Vec::new(),
        lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
        diagnosis: sig_err.summary(),
        snapshot_stats: None,
    }
}

/// Compare the executed order (`task-order.txt`) with `requested`:
/// - For a passing build (`passed == true`), require ALL requested tasks to appear in
///   `executed_tasks` in the exact requested order (reject empty/partial logs).
/// - For a failing build (`passed == false`), require a non-empty valid prefix of the requested
///   order matching up to the failure point (reject empty/header-only logs and skipped tasks).
fn verify_executed_task_order(project_dir: &Path, requested: &[String], passed: bool) -> Result<()> {
    let Some(report_path) = validate_task_order_report_path(project_dir)? else {
        return Err(OrderNotVerified {
            requested: requested.to_vec(),
            passed,
        }
        .into());
    };
    let raw = match fs::read_to_string(&report_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(OrderNotVerified {
                requested: requested.to_vec(),
                passed,
            }
            .into());
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed to read task-order report '{}'", report_path.display())
            });
        }
    };
    let requested_set: BTreeSet<&str> = requested.iter().map(String::as_str).collect();
    let executed: Vec<String> = parse_task_order_text(&raw)
        .into_iter()
        .filter(|t| requested_set.contains(t.as_str()))
        .collect();
    let valid = if requested.is_empty() {
        true
    } else if passed {
        executed == requested
    } else {
        !executed.is_empty() && requested.starts_with(&executed)
    };
    if valid {
        Ok(())
    } else {
        Err(OrderNotEnforced {
            requested: requested.to_vec(),
            executed,
            passed,
        }
        .into())
    }
}

/// Execute Gradle with either an explicit `-Prewind.taskOrder=...` or a seed-based
/// `-Prewind.taskOrderSeed=...` (with optional `-Prewind.swapTaskPair=TaskA,TaskB`).
#[allow(clippy::too_many_arguments)]
pub fn execute_gradle_with_task_control(
    project_dir: &Path,
    gradlew: &Path,
    tasks: &[String],
    gradle_args: &[String],
    output_files: &[String],
    explicit_order: Option<&[String]>,
    task_order_seed: Option<u64>,
    swap_pair: Option<(&str, &str)>,
) -> Result<TaskOrderEval> {
    execute_gradle_with_task_control_options(
        project_dir,
        gradlew,
        tasks,
        gradle_args,
        output_files,
        explicit_order,
        task_order_seed,
        swap_pair,
        TaskControlOptions::default(),
    )
}

/// Execute Gradle with an explicit `-Prewind.taskOrder=...` task sequence.
pub fn execute_gradle_task_order(
    project_dir: &Path,
    gradlew: &Path,
    cfg: &BisectTasksConfig,
    order: &[String],
) -> Result<TaskOrderEval> {
    execute_gradle_with_task_control(
        project_dir,
        gradlew,
        &cfg.tasks,
        &cfg.gradle_args,
        &cfg.output_files,
        Some(order),
        None,
        None,
    )
}

/// [`execute_gradle_task_order`] also returning the effective Configuration Cache mode,
/// honoring an explicit Configuration Cache pinning override (`Some(false)` forces CC off).
pub(crate) fn execute_gradle_task_order_with_cc_mode(
    project_dir: &Path,
    gradlew: &Path,
    cfg: &BisectTasksConfig,
    order: &[String],
    configuration_cache: Option<bool>,
) -> Result<(TaskOrderEval, Option<bool>)> {
    execute_gradle_with_task_control_options_with_cc(
        project_dir,
        gradlew,
        &cfg.tasks,
        &cfg.gradle_args,
        &cfg.output_files,
        Some(order),
        None,
        None,
        TaskControlOptions {
            configuration_cache,
            ..Default::default()
        },
    )
}

/// Execute Gradle for either a clean prefix/full task sequence (`reset_clean_before_run == true`)
/// or a CoW-restored suffix-only run (`reset_clean_before_run == false`, omitting `--rerun-tasks`).
pub fn execute_gradle_task_order_with_snapshot_control(
    project_dir: &Path,
    gradlew: &Path,
    cfg: &BisectTasksConfig,
    tasks_to_run: &[String],
    reset_clean_before_run: bool,
) -> Result<TaskOrderEval> {
    let _project_lock = ProjectTaskOrderLockGuard::acquire(project_dir)?;
    let _order_guard = if !tasks_to_run.is_empty() {
        Some(ActiveTaskOrderFileGuard::write(project_dir, 0, tasks_to_run)?)
    } else {
        None
    };

    let use_no_daemon = cfg.gradle_args.iter().any(|a| a == "--no-daemon")
        || env_is_truthy("REWIND_BISECT_NO_DAEMON");
    let toolchains_root = default_toolchains_root();
    let vm_bridges_linux_jdk =
        cfg!(target_os = "macos") && cfg.snapshot.mode == SnapshotMode::Criu;
    let jdk_env = if !vm_bridges_linux_jdk {
        resolve_jdk_env_for_snapshot(&cfg.snapshot, &toolchains_root)?
    } else {
        Vec::new()
    };

    // Host path: not injected for runs that execute inside a CRIU/VM backend.
    let injected_init = if matches!(cfg.snapshot.mode, SnapshotMode::Criu | SnapshotMode::Vm) {
        None
    } else {
        auto_rewind_init_script_with(project_dir, &cfg.gradle_args, &InitScriptLookupRoots::from_env())
    };

    let verify_order = !tasks_to_run.is_empty()
        && is_real_gradle_project_dir(project_dir)
        && !matches!(cfg.snapshot.mode, SnapshotMode::Criu | SnapshotMode::Vm);

    let run_once = |no_daemon_flag: bool| -> Result<std::process::Output> {
        if reset_clean_before_run && is_real_gradle_project_dir(project_dir) {
            validate_real_gradle_project_dir(project_dir)?;
            clean_all_gradle_build_dirs(project_dir)?;
        }
        if verify_order {
            clear_stale_task_order_report(project_dir)?;
        }

        let mut args = Vec::new();
        if let Some(script) = &injected_init {
            args.push("-I".to_string());
            args.push(script.display().to_string());
        }
        args.extend(tasks_to_run.iter().cloned());
        if !tasks_to_run.is_empty() {
            args.push(format!("-Prewind.taskOrder={}", tasks_to_run.join(",")));
        }
        if reset_clean_before_run {
            args.push("--rerun-tasks".to_string());
        }
        if no_daemon_flag && !cfg.gradle_args.iter().any(|a| a == "--no-daemon") {
            args.push("--no-daemon".to_string());
        }
        if !has_max_workers_arg(&cfg.gradle_args) {
            args.push("--max-workers=2".to_string());
        }
        args.extend(cfg.gradle_args.iter().cloned());
        if !args
            .iter()
            .any(|a| a == "--build-cache" || a == "--no-build-cache")
        {
            args.push("--no-build-cache".to_string());
        }

        let prefix_k = if reset_clean_before_run {
            Some(tasks_to_run.len())
        } else {
            None
        };
        for extra in build_gradle_snapshot_args(&cfg.snapshot, prefix_k) {
            if !args.contains(&extra) {
                args.push(extra);
            }
        }

        let mut cmd_spec = SnapshotCommandSpec {
            program: gradlew.display().to_string(),
            args,
            env: jdk_env.clone(),
            cwd: Some(project_dir.to_path_buf()),
        };
        if matches!(cfg.snapshot.mode, SnapshotMode::Criu | SnapshotMode::Vm) {
            let backend = backend_for_mode(cfg.snapshot.mode);
            cmd_spec =
                backend.prepare_command(&cmd_spec, project_dir, &cfg.snapshot, &toolchains_root)?;
        }

        let mut cmd = Command::new(&cmd_spec.program);
        apply_snapshot_command_spec(&mut cmd, &cmd_spec);
        cmd.output().with_context(|| {
            format!(
                "failed to execute {} in {}",
                gradlew.display(),
                project_dir.display()
            )
        })
    };

    let mut output = run_once(use_no_daemon)?;
    check_gradle_signal_termination(output.status, tasks_to_run, &output.stdout, &output.stderr)?;
    if !output.status.success()
        && !use_no_daemon
        && looks_like_daemon_crash(&output.stdout, &output.stderr)
    {
        output = run_once(true)?;
        check_gradle_signal_termination(
            output.status,
            tasks_to_run,
            &output.stdout,
            &output.stderr,
        )?;
    }

    let passed = output.status.success();
    if verify_order {
        verify_executed_task_order(project_dir, tasks_to_run, passed)?;
    }
    let output_hashes = hash_output_files(project_dir, &cfg.output_files)?;
    let excerpt = if !passed {
        build_error_excerpt(&output.stdout, &output.stderr)
    } else {
        String::new()
    };

    Ok(TaskOrderEval {
        passed,
        output_hashes,
        excerpt,
    })
}

fn downgrade_snapshot_report_budget_exhausted(
    mut report: BisectTasksReport,
    stats: BuildSnapshotStats,
    max_runs: usize,
) -> BisectTasksReport {
    let candidate = if !report.critical_fail_order.is_empty() {
        std::mem::take(&mut report.critical_fail_order)
    } else {
        report.minimal_subset.clone()
    };
    report.status = "budget_exhausted".to_string();
    report.transition_index = None;
    report.minimal_subset = candidate;
    report.critical_pass_order.clear();
    report.critical_fail_order.clear();
    report.critical_pair = None;
    report.truncated_by_budget = true;
    report.diagnosis = format!(
        "Evaluation budget ({max_runs}) exhausted before full-order clean confirmation of both critical witnesses."
    );
    report.snapshot_stats = Some(stats);
    report
}

fn downgrade_snapshot_report_unconfirmed(
    mut report: BisectTasksReport,
    stats: BuildSnapshotStats,
    status: &str,
    diagnosis: String,
    failure_excerpt: Option<String>,
) -> BisectTasksReport {
    report.status = status.to_string();
    report.transition_index = None;
    report.minimal_subset.clear();
    report.critical_pass_order.clear();
    report.critical_fail_order.clear();
    report.critical_pair = None;
    report.divergent_output_paths.clear();
    if let Some(ex) = failure_excerpt {
        report.failure_excerpt = Some(ex);
    }
    report.diagnosis = diagnosis;
    report.snapshot_stats = Some(stats);
    report
}

fn confirm_full_clean_order<F>(
    order: &[String],
    full_clean_orders: &mut HashMap<Vec<String>, TaskOrderEval>,
    runs_executed: &mut usize,
    max_runs: usize,
    stats: &mut BuildSnapshotStats,
    eval: &mut F,
) -> Result<Option<TaskOrderEval>>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    if let Some(ev) = full_clean_orders.get(order) {
        return Ok(Some(ev.clone()));
    }
    if *runs_executed >= max_runs {
        return Ok(None);
    }
    *runs_executed += 1;
    stats.full_runs += 1;
    let ev = eval(order, true)?;
    full_clean_orders.insert(order.to_vec(), ev.clone());
    Ok(Some(ev))
}

fn confirm_both_orders_failed_clean<F>(
    mut report: BisectTasksReport,
    full_clean_orders: &mut HashMap<Vec<String>, TaskOrderEval>,
    max_runs: usize,
    mut stats: BuildSnapshotStats,
    eval: &mut F,
) -> Result<BisectTasksReport>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    let pass_baseline = report.passing_order.clone();
    let fail_baseline = report.failing_order.clone();

    let Some(confirm_pass) = confirm_full_clean_order(
        &pass_baseline,
        full_clean_orders,
        &mut report.runs_executed,
        max_runs,
        &mut stats,
        eval,
    )?
    else {
        report.truncated_by_budget = true;
        return Ok(downgrade_snapshot_report_unconfirmed(
            report,
            stats,
            "inconclusive",
            format!(
                "Evaluation budget ({max_runs}) exhausted before full-order clean confirmation of both baselines."
            ),
            None,
        ));
    };
    if confirm_pass.passed {
        return Ok(downgrade_snapshot_report_unconfirmed(
            report,
            stats,
            "inconclusive",
            format!(
                "Full-order clean confirmation of baseline order [{}] passed instead of reproducing the prefix-only failure.",
                pass_baseline.join(", ")
            ),
            None,
        ));
    }

    let Some(confirm_fail) = confirm_full_clean_order(
        &fail_baseline,
        full_clean_orders,
        &mut report.runs_executed,
        max_runs,
        &mut stats,
        eval,
    )?
    else {
        report.truncated_by_budget = true;
        return Ok(downgrade_snapshot_report_unconfirmed(
            report,
            stats,
            "inconclusive",
            format!(
                "Evaluation budget ({max_runs}) exhausted before full-order clean confirmation of both baselines."
            ),
            non_empty_string(&confirm_pass.excerpt),
        ));
    };
    if confirm_fail.passed {
        return Ok(downgrade_snapshot_report_unconfirmed(
            report,
            stats,
            "inconclusive",
            format!(
                "Full-order clean confirmation of baseline order [{}] passed instead of reproducing the prefix-only failure.",
                fail_baseline.join(", ")
            ),
            None,
        ));
    }

    let pass_id = normalize_build_failure_identity(&confirm_pass.excerpt);
    let fail_id = normalize_build_failure_identity(&confirm_fail.excerpt);
    let clean_excerpt =
        non_empty_string(&confirm_pass.excerpt).or_else(|| non_empty_string(&confirm_fail.excerpt));
    match (pass_id, fail_id) {
        (Some(na), Some(nb)) if na == nb => {
            if let Some(ex) = clean_excerpt {
                report.failure_excerpt = Some(ex);
            }
            report.snapshot_stats = Some(stats);
            Ok(report)
        }
        (Some(_), Some(_)) => Ok(downgrade_snapshot_report_unconfirmed(
            report,
            stats,
            "different_failures",
            "Full-order clean confirmation of both baseline orders failed with different failure identities; cannot conclude a task-order-independent build failure.".to_string(),
            clean_excerpt,
        )),
        _ => Ok(downgrade_snapshot_report_unconfirmed(
            report,
            stats,
            "inconclusive",
            "Full-order clean confirmation of both baseline orders failed without establishing substantive failure identity (empty or Gradle boilerplate-only output); cannot conclude a deterministic build failure.".to_string(),
            clean_excerpt,
        )),
    }
}

fn run_bisect_tasks_with_cache<F>(
    project_dir: &Path,
    passing_order: &[String],
    failing_order: &[String],
    cfg: &BisectTasksConfig,
    cache: &mut BuildPrefixSnapshotCache,
    mut eval: F,
) -> Result<BisectTasksReport>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    let max_runs = cfg.max_runs.max(1);
    let mut stats = BuildSnapshotStats::default();
    let mut full_clean_orders: HashMap<Vec<String>, TaskOrderEval> = HashMap::new();
    let outcome = bisect_task_order_with_budgeted_eval_and_outcome(
        passing_order,
        failing_order,
        max_runs,
        |order, remaining| {
            let req = AcceleratedEvalRequest {
                project_dir,
                tasks: &cfg.tasks,
                gradle_args: &cfg.gradle_args,
                output_files: &cfg.output_files,
                order,
                snapshot: &cfg.snapshot,
            };
            evaluate_task_order_with_snapshot_cache_budgeted(
                cache,
                &mut stats,
                &req,
                remaining,
                |tasks_to_run, reset_clean_before_run| {
                    let ev = eval(tasks_to_run, reset_clean_before_run)?;
                    if reset_clean_before_run && tasks_to_run == order {
                        full_clean_orders.insert(order.to_vec(), ev.clone());
                    }
                    Ok(ev)
                },
            )
        },
    )?;

    let mut report = outcome.report;
    if report.status == "both_orders_failed" {
        return match confirm_both_orders_failed_clean(
            report.clone(),
            &mut full_clean_orders,
            max_runs,
            stats.clone(),
            &mut eval,
        ) {
            Ok(confirmed) => Ok(confirmed),
            Err(err) => {
                if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                    let mut rep = downgrade_snapshot_report_unconfirmed(
                        report,
                        stats,
                        "inconclusive",
                        sig_err.summary(),
                        None,
                    );
                    rep.failure_excerpt = None;
                    return Ok(rep);
                }
                Err(err)
            }
        };
    }
    if report.status != "found_critical_pair" {
        report.snapshot_stats = Some(stats);
        return Ok(report);
    }

    let discovery_outcome = outcome.discovery_outcome.unwrap_or_else(|| {
        if report.failure_excerpt.is_some() {
            BuildDiscoveryOutcomeKind::BuildFailure
        } else {
            BuildDiscoveryOutcomeKind::OutputDivergence
        }
    });

    let pass_witness = report.critical_pass_order.clone();
    let fail_witness = report.critical_fail_order.clone();

    let confirm_pass = match confirm_full_clean_order(
        &pass_witness,
        &mut full_clean_orders,
        &mut report.runs_executed,
        max_runs,
        &mut stats,
        &mut eval,
    ) {
        Ok(Some(ev)) => ev,
        Ok(None) => {
            return Ok(downgrade_snapshot_report_budget_exhausted(
                report, stats, max_runs,
            ));
        }
        Err(err) => {
            if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                let mut rep = downgrade_snapshot_report_unconfirmed(
                    report,
                    stats,
                    "inconclusive",
                    sig_err.summary(),
                    None,
                );
                rep.failure_excerpt = None;
                return Ok(rep);
            }
            return Err(err);
        }
    };

    if !confirm_pass.passed {
        return Ok(downgrade_snapshot_report_unconfirmed(
            report,
            stats,
            "inconclusive",
            format!(
                "Full-order clean confirmation of bisected passing witness [{}] unexpectedly failed instead of passing.",
                pass_witness.join(", ")
            ),
            non_empty_string(&confirm_pass.excerpt),
        ));
    }

    let confirm_fail = match confirm_full_clean_order(
        &fail_witness,
        &mut full_clean_orders,
        &mut report.runs_executed,
        max_runs,
        &mut stats,
        &mut eval,
    ) {
        Ok(Some(ev)) => ev,
        Ok(None) => {
            return Ok(downgrade_snapshot_report_budget_exhausted(
                report, stats, max_runs,
            ));
        }
        Err(err) => {
            if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                let mut rep = downgrade_snapshot_report_unconfirmed(
                    report,
                    stats,
                    "inconclusive",
                    sig_err.summary(),
                    None,
                );
                rep.failure_excerpt = None;
                return Ok(rep);
            }
            return Err(err);
        }
    };

    match discovery_outcome {
        BuildDiscoveryOutcomeKind::BuildFailure => {
            if confirm_fail.passed {
                return Ok(downgrade_snapshot_report_unconfirmed(
                    report,
                    stats,
                    if confirm_fail.output_hashes == confirm_pass.output_hashes {
                        "inconclusive"
                    } else {
                        "different_failures"
                    },
                    format!(
                        "Full-order clean confirmation of bisected failing witness [{}] passed instead of reproducing the discovered build failure.",
                        fail_witness.join(", ")
                    ),
                    None,
                ));
            }
            if let Some(ref expected_excerpt) = report.failure_excerpt {
                let orig = TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: expected_excerpt.clone(),
                };
                if !build_failure_identity_matches(&orig, &confirm_fail) {
                    return Ok(downgrade_snapshot_report_unconfirmed(
                        report,
                        stats,
                        "different_failures",
                        format!(
                            "Full-order clean confirmation of bisected failing witness [{}] failed with a different or empty failure identity.",
                            fail_witness.join(", ")
                        ),
                        non_empty_string(&confirm_fail.excerpt),
                    ));
                }
            }
        }
        BuildDiscoveryOutcomeKind::OutputDivergence => {
            if !confirm_fail.passed {
                return Ok(downgrade_snapshot_report_unconfirmed(
                    report,
                    stats,
                    "different_failures",
                    format!(
                        "Full-order clean confirmation of bisected failing witness [{}] failed instead of reproducing output-hash divergence.",
                        fail_witness.join(", ")
                    ),
                    non_empty_string(&confirm_fail.excerpt),
                ));
            }
            if is_equivalent_pass(&confirm_fail, &confirm_pass) {
                return Ok(downgrade_snapshot_report_unconfirmed(
                    report,
                    stats,
                    "inconclusive",
                    format!(
                        "Full-order clean confirmation of bisected failing witness [{}] passed with identical output hashes.",
                        fail_witness.join(", ")
                    ),
                    None,
                ));
            }
            let actual_div =
                divergent_output_paths(&confirm_pass.output_hashes, &confirm_fail.output_hashes);
            if !report.divergent_output_paths.is_empty()
                && actual_div != report.divergent_output_paths
            {
                let diag = format!(
                    "Full-order clean confirmation of bisected failing witness [{}] diverged on [{}] instead of discovered [{}].",
                    fail_witness.join(", "),
                    actual_div.join(", "),
                    report.divergent_output_paths.join(", ")
                );
                return Ok(downgrade_snapshot_report_unconfirmed(
                    report,
                    stats,
                    "different_failures",
                    diag,
                    None,
                ));
            }
        }
    }

    report.snapshot_stats = Some(stats);
    Ok(report)
}

/// Bisect a passing vs failing task ordering with optional CoW prefix snapshot acceleration.
///
/// When `cfg.snapshot.mode == SnapshotMode::None`, behaves identically to
/// [`bisect_task_order_with_eval`] with `snapshot_stats: None`.
pub fn run_bisect_tasks_with_eval_and_snapshots<F>(
    project_dir: &Path,
    passing_order: &[String],
    failing_order: &[String],
    cfg: &BisectTasksConfig,
    mut eval: F,
) -> Result<BisectTasksReport>
where
    F: FnMut(&[String], bool) -> Result<TaskOrderEval>,
{
    if cfg.snapshot.mode == SnapshotMode::None {
        return bisect_task_order_with_eval(
            passing_order,
            failing_order,
            cfg.max_runs.max(1),
            |order| eval(order, true),
        );
    }

    let mut cache = BuildPrefixSnapshotCache::new_temp("bisect-tasks-prefix")?;
    if cfg.snapshot.mode == SnapshotMode::Turbo {
        let _ = cache.ensure_shared_build_cache()?;
    }
    run_bisect_tasks_with_cache(
        project_dir,
        passing_order,
        failing_order,
        cfg,
        &mut cache,
        eval,
    )
}

fn flip_pair_in_order(order: &[String], earlier: &str, later: &str) -> Option<Vec<String>> {
    let idx_a = order.iter().position(|t| t == earlier)?;
    let idx_b = order.iter().position(|t| t == later)?;
    if idx_a >= idx_b {
        return None;
    }
    let mut flipped = order.to_vec();
    flipped.swap(idx_a, idx_b);
    Some(flipped)
}

fn normalize_io_path(project_dir: &Path, canonical_project: &Path, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return String::new();
    }
    let p = Path::new(trimmed);
    let rel = if p.is_absolute() {
        p.strip_prefix(project_dir)
            .or_else(|_| p.strip_prefix(canonical_project))
            .map(|r| r.to_string_lossy().into_owned())
            .unwrap_or_else(|_| trimmed.to_string())
    } else {
        trimmed.to_string()
    };
    let normalized = rel.replace('\\', "/");
    let mut s = normalized.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.trim_end_matches('/').to_string()
}

fn collect_io_paths_from_value(
    val: Option<&Value>,
    project_dir: &Path,
    canonical_project: &Path,
) -> Vec<String> {
    let Some(val) = val else {
        return Vec::new();
    };
    let mut out = BTreeSet::new();
    match val {
        Value::Array(items) => {
            for item in items {
                let raw = match item {
                    Value::String(s) => Some(s.as_str()),
                    Value::Object(obj) => obj
                        .get("path")
                        .or_else(|| obj.get("filePath"))
                        .and_then(|v| v.as_str()),
                    _ => None,
                };
                if let Some(s) = raw {
                    let norm = normalize_io_path(project_dir, canonical_project, s);
                    if !norm.is_empty() {
                        out.insert(norm);
                    }
                }
            }
        }
        Value::Object(obj) => {
            for k in obj.keys() {
                let norm = normalize_io_path(project_dir, canonical_project, k);
                if !norm.is_empty() {
                    out.insert(norm);
                }
            }
        }
        _ => {}
    }
    out.into_iter().collect()
}

fn io_paths_overlap(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

fn record_task_io_object(
    obj: &serde_json::Map<String, Value>,
    project_dir: &Path,
    canonical_project: &Path,
    task_inputs: &mut BTreeMap<String, BTreeSet<String>>,
    task_outputs: &mut BTreeMap<String, BTreeSet<String>>,
) {
    let task_path = obj
        .get("taskPath")
        .or_else(|| obj.get("task_path"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if task_path.is_empty() {
        return;
    }
    let ins_entry = task_inputs.entry(task_path.to_string()).or_default();
    for key in ["readFiles", "inputs", "inputFiles", "declaredInputs"] {
        for p in collect_io_paths_from_value(obj.get(key), project_dir, canonical_project) {
            ins_entry.insert(p);
        }
    }
    let outs_entry = task_outputs.entry(task_path.to_string()).or_default();
    for key in [
        "writtenFiles",
        "outputFiles",
        "outputs",
        "outputDirs",
        "declaredOutputs",
    ] {
        for p in collect_io_paths_from_value(obj.get(key), project_dir, canonical_project) {
            outs_entry.insert(p);
        }
    }
}

/// Discover candidate `(writer, reader)` / overlapping task pairs from
/// `hermeticity-report.json`, `task-io-manifest.json`, and per-task `task-io/*.json` manifests.
pub fn discover_io_overlap_candidate_pairs(project_dir: &Path) -> Vec<(String, String)> {
    let mut pairs: BTreeSet<(String, String)> = discover_targeted_overlap_pairs(project_dir)
        .into_iter()
        .collect();

    let canonical_project =
        fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let mut task_io_dirs = vec![
        project_dir.join("build/reports/rewind/task-io"),
        project_dir.join(".rewind/task-io"),
    ];
    if let Ok(entries) = fs::read_dir(project_dir) {
        let mut subdirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
            .filter(|e| {
                let name = e.file_name();
                let s = name.to_string_lossy();
                !matches!(s.as_ref(), ".git" | ".gradle" | ".rewind" | "build")
            })
            .map(|e| e.path().join("build/reports/rewind/task-io"))
            .collect();
        subdirs.sort();
        task_io_dirs.extend(subdirs);
    }

    let mut task_inputs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut task_outputs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for dir in task_io_dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut json_files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect();
        json_files.sort();
        for path in json_files {
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(root) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            match &root {
                Value::Object(obj) => {
                    record_task_io_object(
                        obj,
                        project_dir,
                        &canonical_project,
                        &mut task_inputs,
                        &mut task_outputs,
                    );
                    if let Some(tasks) = obj.get("tasks").and_then(|v| v.as_array()) {
                        for item in tasks {
                            if let Some(task_obj) = item.as_object() {
                                record_task_io_object(
                                    task_obj,
                                    project_dir,
                                    &canonical_project,
                                    &mut task_inputs,
                                    &mut task_outputs,
                                );
                            }
                        }
                    }
                }
                Value::Array(items) => {
                    for item in items {
                        if let Some(task_obj) = item.as_object() {
                            record_task_io_object(
                                task_obj,
                                project_dir,
                                &canonical_project,
                                &mut task_inputs,
                                &mut task_outputs,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    for (writer, outs) in &task_outputs {
        for (reader, ins) in &task_inputs {
            if writer == reader {
                continue;
            }
            if outs
                .iter()
                .any(|o| ins.iter().any(|i| io_paths_overlap(o, i)))
            {
                pairs.insert((writer.clone(), reader.clone()));
            }
        }
    }

    let writers: Vec<(&String, &BTreeSet<String>)> = task_outputs.iter().collect();
    for i in 0..writers.len() {
        for j in (i + 1)..writers.len() {
            let (w1, outs1) = writers[i];
            let (w2, outs2) = writers[j];
            if outs1
                .iter()
                .any(|p1| outs2.iter().any(|p2| io_paths_overlap(p1, p2)))
            {
                pairs.insert((w1.clone(), w2.clone()));
            }
        }
    }

    pairs.into_iter().collect()
}

/// Filter `overlap_pairs` down to pairs present in both `passing_order` and `failing_order`
/// whose relative order is inverted, normalized so `.0` appears before `.1` in `passing_order`.
pub fn prefilter_candidate_pairs_for_orders(
    passing_order: &[String],
    failing_order: &[String],
    overlap_pairs: &[(String, String)],
) -> Vec<(String, String)> {
    let pass_pos: HashMap<&str, usize> = passing_order
        .iter()
        .enumerate()
        .map(|(i, t)| (t.as_str(), i))
        .collect();
    let fail_pos: HashMap<&str, usize> = failing_order
        .iter()
        .enumerate()
        .map(|(i, t)| (t.as_str(), i))
        .collect();

    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut out = Vec::new();
    for (a, b) in overlap_pairs {
        let (Some(&pa), Some(&pb)) = (pass_pos.get(a.as_str()), pass_pos.get(b.as_str())) else {
            continue;
        };
        let (Some(&fa), Some(&fb)) = (fail_pos.get(a.as_str()), fail_pos.get(b.as_str())) else {
            continue;
        };
        if pa == pb || fa == fb {
            continue;
        }
        let inverted = (pa < pb && fa > fb) || (pb < pa && fb > fa);
        if !inverted {
            continue;
        }
        let normalized = if pa < pb {
            (a.clone(), b.clone())
        } else {
            (b.clone(), a.clone())
        };
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    out
}

fn infer_cc_from_gradle_args(gradle_args: &[String]) -> Option<bool> {
    if gradle_args.iter().any(|a| a == "--no-configuration-cache") {
        Some(false)
    } else if gradle_args.iter().any(|a| a == "--configuration-cache") {
        Some(true)
    } else {
        None
    }
}

fn bisect_task_order_with_overlap_prefilter_pass<F>(
    passing_order: &[String],
    failing_order: &[String],
    overlap_pairs: &[(String, String)],
    max_runs: usize,
    initial_cache: HashMap<Vec<String>, TaskOrderEval>,
    should_abort: &dyn Fn() -> bool,
    eval: F,
) -> Result<(BisectTasksReport, usize, usize)>
where
    F: FnMut(&[String], &mut usize) -> Result<Option<TaskOrderEval>>,
{
    let mut runner = CachedEvaluator::with_cache(eval, max_runs, initial_cache);
    let ready = match prepare_bisection_baselines(&mut runner, passing_order, failing_order)? {
        BaselinePreparation::EarlyReport(report) => {
            return Ok((report, runner.runs_executed, runner.cache_hits));
        }
        BaselinePreparation::Ready(ready) => ready,
    };

    let candidates =
        prefilter_candidate_pairs_for_orders(&ready.norm_pass, &ready.norm_fail, overlap_pairs);
    let mut pre_runs = 0usize;
    let remaining_after_baselines = max_runs.saturating_sub(runner.runs_executed);
    let pre_budget = if remaining_after_baselines >= 6 {
        (remaining_after_baselines / 2).min(16)
    } else {
        remaining_after_baselines
    };

    if !candidates.is_empty() && pre_budget >= 2 {
        for (producer, consumer) in candidates {
            if pre_runs + 2 > pre_budget {
                break;
            }
            let pass_pair = vec![producer.clone(), consumer.clone()];
            let fail_pair = vec![consumer.clone(), producer.clone()];

            let before = runner.runs_executed;
            let Some(p_eval) = runner.run(&pass_pair)? else {
                break;
            };
            pre_runs += runner.runs_executed.saturating_sub(before);
            if !is_equivalent_pass(&p_eval, &ready.base_eval) {
                continue;
            }

            let before = runner.runs_executed;
            let Some(f_eval) = runner.run(&fail_pair)? else {
                break;
            };
            pre_runs += runner.runs_executed.saturating_sub(before);
            if matches_original_build_failure(&f_eval, &ready.base_eval, &ready.end_eval) {
                let critical_pair = build_critical_pair(producer.clone(), consumer.clone());
                let diagnosis = format!(
                    "Critical task-order pair found via I/O-overlap pre-filtering in {pre_runs} prefilter run(s) ({} total runs): `{producer}` must run before `{consumer}` (reduced from {} tasks to 2 minimal tasks). Fix: {}",
                    runner.runs_executed,
                    ready.norm_pass.len(),
                    critical_pair.kotlin_fix
                );
                let report_divergent_paths = if ready.end_eval.passed {
                    divergent_output_paths(
                        &ready.base_eval.output_hashes,
                        &ready.end_eval.output_hashes,
                    )
                } else {
                    Vec::new()
                };
                return Ok((
                    BisectTasksReport {
                        status: "found_critical_pair".to_string(),
                        passing_order: ready.norm_pass,
                        failing_order: ready.norm_fail,
                        interpolation_steps: ready.interp.len(),
                        transition_index: None,
                        minimal_subset: pass_pair.clone(),
                        critical_pass_order: pass_pair,
                        critical_fail_order: fail_pair,
                        critical_pair: Some(critical_pair),
                        runs_executed: runner.runs_executed,
                        cache_hits: runner.cache_hits,
                        truncated_by_budget: false,
                        failure_excerpt: non_empty_string(&f_eval.excerpt)
                            .or_else(|| non_empty_string(&ready.end_eval.excerpt)),
                        divergent_output_paths: report_divergent_paths,
                        lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
                        diagnosis,
                        snapshot_stats: None,
                    },
                    runner.runs_executed,
                    runner.cache_hits,
                ));
            }
        }
    }

    if should_abort() {
        return Ok((
            BisectTasksReport {
                status: "budget_exhausted".to_string(),
                passing_order: ready.norm_pass,
                failing_order: ready.norm_fail,
                interpolation_steps: ready.interp.len(),
                transition_index: None,
                minimal_subset: Vec::new(),
                critical_pass_order: Vec::new(),
                critical_fail_order: Vec::new(),
                critical_pair: None,
                runs_executed: runner.runs_executed,
                cache_hits: runner.cache_hits,
                truncated_by_budget: true,
                failure_excerpt: None,
                divergent_output_paths: Vec::new(),
                lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
                diagnosis: "Restarting bisection after Configuration Cache fallback.".to_string(),
                snapshot_stats: None,
            },
            runner.runs_executed,
            runner.cache_hits,
        ));
    }

    let report = bisect_ready_baselines(&mut runner, ready, max_runs)?.report;
    Ok((report, runner.runs_executed, runner.cache_hits))
}

/// Probe inverted I/O-overlap candidate pairs with Configuration Cache mode propagation:
/// if Gradle falls back to `--no-configuration-cache` after earlier CC-enabled runs, pins CC off,
/// discards stale CC-enabled cached results, and re-establishes baselines and witnesses under
/// `--no-configuration-cache`.
pub(crate) fn bisect_task_order_with_overlap_prefilter_and_cc<F>(
    passing_order: &[String],
    failing_order: &[String],
    overlap_pairs: &[(String, String)],
    max_runs: usize,
    initial_cc: Option<bool>,
    mut eval_with_cc: F,
) -> Result<BisectTasksReport>
where
    F: FnMut(&[String], Option<bool>) -> Result<(TaskOrderEval, Option<bool>)>,
{
    if passing_order.is_empty() || failing_order.is_empty() {
        bail!("both passing_order and failing_order must be non-empty");
    }
    if max_runs == 0 {
        bail!("max_runs must be >= 1");
    }

    let pinned_cc = std::cell::Cell::new(initial_cc);
    let mut total_runs_executed = 0usize;
    let mut total_cache_hits = 0usize;
    let mut seeded_eval: Option<(Vec<String>, TaskOrderEval)> = None;

    loop {
        let remaining_budget = max_runs.saturating_sub(total_runs_executed);
        if remaining_budget == 0 {
            let (norm_pass, norm_fail) = normalize_order_pair(passing_order, failing_order);
            let interp = build_inversion_interpolation(&norm_pass, &norm_fail);
            return Ok(BisectTasksReport {
                status: "budget_exhausted".to_string(),
                passing_order: norm_pass,
                failing_order: norm_fail,
                interpolation_steps: interp.len(),
                transition_index: None,
                minimal_subset: Vec::new(),
                critical_pass_order: Vec::new(),
                critical_fail_order: Vec::new(),
                critical_pair: None,
                runs_executed: total_runs_executed,
                cache_hits: total_cache_hits,
                truncated_by_budget: true,
                failure_excerpt: None,
                divergent_output_paths: Vec::new(),
                lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
                diagnosis: format!(
                    "Evaluation budget ({max_runs}) exhausted while re-establishing baselines under --no-configuration-cache."
                ),
                snapshot_stats: None,
            });
        }

        let mut initial_cache = HashMap::new();
        if let Some((order, ev)) = seeded_eval.take() {
            initial_cache.insert(order, ev);
        }

        let prior_cc_runs = std::cell::Cell::new(0usize);
        let pass_calls = std::cell::Cell::new(0usize);
        let fallback_restart: std::cell::RefCell<Option<(Vec<String>, TaskOrderEval)>> =
            std::cell::RefCell::new(None);

        let pass_res = bisect_task_order_with_overlap_prefilter_pass(
            passing_order,
            failing_order,
            overlap_pairs,
            remaining_budget,
            initial_cache,
            &|| fallback_restart.borrow().is_some(),
            |order, remaining| {
                if fallback_restart.borrow().is_some() || *remaining == 0 {
                    return Ok(None);
                }
                *remaining -= 1;
                pass_calls.set(pass_calls.get() + 1);
                let was_cc_disabled = pinned_cc.get() == Some(false);
                let (ev, eff_cc) = eval_with_cc(order, pinned_cc.get())?;
                if let Some(mode) = eff_cc {
                    if !was_cc_disabled && !mode {
                        pinned_cc.set(Some(false));
                        if prior_cc_runs.get() > 0 {
                            *fallback_restart.borrow_mut() = Some((order.to_vec(), ev));
                            return Ok(None);
                        }
                    } else if !was_cc_disabled {
                        pinned_cc.set(Some(mode));
                    }
                }
                if pinned_cc.get() != Some(false) {
                    prior_cc_runs.set(prior_cc_runs.get() + 1);
                }
                Ok(Some(ev))
            },
        );
        let (mut report, pass_runs, pass_hits) = match pass_res {
            Ok(tuple) => tuple,
            Err(err) => {
                if let Some(sig_err) = err.downcast_ref::<GradleSignalTerminated>() {
                    let (norm_pass, norm_fail) = normalize_order_pair(passing_order, failing_order);
                    let interp = build_inversion_interpolation(&norm_pass, &norm_fail);
                    return Ok(build_signal_inconclusive_bisect_report(
                        norm_pass,
                        norm_fail,
                        interp.len(),
                        total_runs_executed + pass_calls.get(),
                        total_cache_hits,
                        sig_err,
                    ));
                }
                return Err(err);
            }
        };

        total_runs_executed += pass_runs;
        total_cache_hits += pass_hits;

        if let Some((order, ev)) = fallback_restart.borrow_mut().take() {
            seeded_eval = Some((order, ev));
            continue;
        }

        report.runs_executed = total_runs_executed;
        report.cache_hits = total_cache_hits;
        return Ok(report);
    }
}

/// Probe inverted I/O-overlap candidate pairs directly as 2-task orders `[producer, consumer]`
/// vs `[consumer, producer]` after validating full-order baselines, before falling back to
/// full interpolation + `ddmin`.
pub fn bisect_task_order_with_overlap_prefilter<F>(
    passing_order: &[String],
    failing_order: &[String],
    overlap_pairs: &[(String, String)],
    max_runs: usize,
    mut eval: F,
) -> Result<BisectTasksReport>
where
    F: FnMut(&[String]) -> Result<TaskOrderEval>,
{
    bisect_task_order_with_overlap_prefilter_and_cc(
        passing_order,
        failing_order,
        overlap_pairs,
        max_runs,
        None,
        |order, _| eval(order).map(|ev| (ev, None)),
    )
}

/// Discover passing & failing Gradle task orders (via `run_gradle_check_build` if omitted)
/// and bisect them against `./gradlew` to isolate the minimal critical task pair.
pub fn run_bisect_tasks(cfg: &BisectTasksConfig) -> Result<BisectTasksReport> {
    let raw_dir = Path::new(&cfg.project_dir);
    if !raw_dir.is_dir() {
        bail!("project_dir '{}' does not exist", raw_dir.display());
    }
    let project_dir = fs::canonicalize(raw_dir).with_context(|| {
        format!(
            "failed to canonicalize project_dir '{}'",
            raw_dir.display()
        )
    })?;
    let gradlew = validate_real_gradle_project_dir(&project_dir)?;

    let (passing_order, failing_order, check_diag) = match (&cfg.passing_order, &cfg.failing_order)
    {
        (Some(p), Some(f)) if !p.is_empty() && !f.is_empty() => {
            (p.clone(), f.clone(), None)
        }
        _ => {
            if cfg.tasks.is_empty() {
                bail!("'tasks' must be non-empty when passing_order or failing_order is omitted");
            }
            let check_report = run_gradle_check_build(&GradleCheckBuildParams {
                project_dir: project_dir.to_string_lossy().into_owned(),
                tasks: cfg.tasks.clone(),
                seeds: cfg.check_seeds.max(2),
                base_seed: cfg.base_seed,
                gradle_args: cfg.gradle_args.clone(),
                output_files: cfg.output_files.clone(),
                stop_on_conflict: Some(true),
                pairwise: true,
                parallel_clones: false,
                jobs: None,
                snapshot: cfg.snapshot.clone(),
                vm_offline: false,
                targeted: false,
            })?;

            let p_opt = cfg
                .passing_order
                .clone()
                .or_else(|| check_report.first_passing.as_ref().map(|p| p.task_order.clone()));
            let mut f_opt = cfg
                .failing_order
                .clone()
                .or_else(|| check_report.first_failure.as_ref().map(|f| f.task_order.clone()));

            if f_opt.is_none() && check_report.output_variants > 1 {
                if let (Some(ref p), Some(pair)) =
                    (&p_opt, check_report.conflicting_task_pairs.first())
                {
                    f_opt = flip_pair_in_order(p, &pair.earlier_in_pass, &pair.later_in_pass);
                }
            }

            match (p_opt, f_opt) {
                (Some(p), Some(f)) if !p.is_empty() && !f.is_empty() => {
                    (p, f, Some(check_report.diagnosis))
                }
                (p_opt, f_opt) => {
                    let (status, failure_excerpt) = match check_report.status {
                        crate::gradle::CheckBuildStatus::AllFailed => (
                            "baseline_failed".to_string(),
                            check_report
                                .first_failure
                                .as_ref()
                                .and_then(|f| non_empty_string(&f.error_excerpt))
                                .or_else(|| {
                                    Some("All check-build runs failed with no passing order.".to_string())
                                }),
                        ),
                        crate::gradle::CheckBuildStatus::HarnessError
                        | crate::gradle::CheckBuildStatus::NotVerified => (
                            "inconclusive".to_string(),
                            check_report
                                .first_failure
                                .as_ref()
                                .and_then(|f| non_empty_string(&f.error_excerpt)),
                        ),
                        crate::gradle::CheckBuildStatus::NondeterministicOutput => (
                            check_report.status.as_str().to_string(),
                            None,
                        ),
                        _ => ("no_conflict".to_string(), None),
                    };
                    let divergent_output_paths = if check_report.status
                        == crate::gradle::CheckBuildStatus::NondeterministicOutput
                    {
                        check_report
                            .output_diffs
                            .iter()
                            .filter(|d| d.same_order_differs)
                            .map(|d| d.path.clone())
                            .collect()
                    } else {
                        Vec::new()
                    };
                    return Ok(BisectTasksReport {
                        status,
                        passing_order: p_opt.unwrap_or_default(),
                        failing_order: f_opt.unwrap_or_default(),
                        interpolation_steps: 0,
                        transition_index: None,
                        minimal_subset: Vec::new(),
                        critical_pass_order: Vec::new(),
                        critical_fail_order: Vec::new(),
                        critical_pair: None,
                        runs_executed: 0,
                        cache_hits: 0,
                        truncated_by_budget: false,
                        failure_excerpt,
                        divergent_output_paths,
                        lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
                        diagnosis: check_report.diagnosis,
                        snapshot_stats: None,
                    });
                }
            }
        }
    };

    let mut report = if cfg.snapshot.mode == SnapshotMode::None {
        let overlap_pairs = discover_io_overlap_candidate_pairs(&project_dir);
        let initial_cc = infer_cc_from_gradle_args(&cfg.gradle_args);
        bisect_task_order_with_overlap_prefilter_and_cc(
            &passing_order,
            &failing_order,
            &overlap_pairs,
            cfg.max_runs.max(1),
            initial_cc,
            |order, cc_mode| {
                execute_gradle_task_order_with_cc_mode(&project_dir, &gradlew, cfg, order, cc_mode)
            },
        )?
    } else {
        let mut cache = BuildPrefixSnapshotCache::new_temp("bisect-tasks-prefix")?;
        let mut effective_cfg = cfg.clone();
        if cfg.snapshot.mode == SnapshotMode::Turbo
            && !effective_cfg
                .gradle_args
                .iter()
                .any(|a| a == "--build-cache" || a == "--no-build-cache")
        {
            effective_cfg
                .gradle_args
                .extend(cache.turbo_cache_gradle_args()?);
        }
        run_bisect_tasks_with_cache(
            &project_dir,
            &passing_order,
            &failing_order,
            &effective_cfg,
            &mut cache,
            |tasks_to_run, reset_clean_before_run| {
                execute_gradle_task_order_with_snapshot_control(
                    &project_dir,
                    &gradlew,
                    &effective_cfg,
                    tasks_to_run,
                    reset_clean_before_run,
                )
            },
        )?
    };
    if report.status == "no_conflict" {
        if let Some(diag) = check_diag {
            report.diagnosis = diag;
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn bisects_six_task_exit_code_failure_to_exact_two_task_pair() {
        let passing = s(&[
            ":prep",
            ":sub-a:gen",
            ":lint",
            ":sub-b:use",
            ":docs",
            ":package",
        ]);
        let failing = s(&[
            ":package",
            ":sub-b:use",
            ":docs",
            ":lint",
            ":sub-a:gen",
            ":prep",
        ]);

        let report = bisect_task_order_with_eval(&passing, &failing, 50, |order| {
            let gen_idx = order.iter().position(|t| t == ":sub-a:gen");
            let use_idx = order.iter().position(|t| t == ":sub-b:use");
            let passed = match (gen_idx, use_idx) {
                (Some(g), Some(u)) => g < u,
                _ => true,
            };
            Ok(TaskOrderEval {
                passed,
                output_hashes: BTreeMap::new(),
                excerpt: if passed {
                    String::new()
                } else {
                    "NoSuchFileException: sub-a/build/generated.txt".to_string()
                },
            })
        })
        .unwrap();

        assert_eq!(report.status, "found_critical_pair");
        assert_eq!(
            report.minimal_subset,
            s(&[":sub-a:gen", ":sub-b:use"])
        );
        assert_eq!(
            report.critical_pass_order,
            s(&[":sub-a:gen", ":sub-b:use"])
        );
        assert_eq!(
            report.critical_fail_order,
            s(&[":sub-b:use", ":sub-a:gen"])
        );
        assert_eq!(
            find_single_adjacent_swap(&report.critical_pass_order, &report.critical_fail_order),
            Some((0, ":sub-a:gen".to_string(), ":sub-b:use".to_string()))
        );
        let pair = report.critical_pair.expect("expected critical_pair");
        assert_eq!(pair.producer_before_in_pass, ":sub-a:gen");
        assert_eq!(pair.consumer_after_in_pass, ":sub-b:use");
        assert!(pair.kotlin_fix.contains("tasks.named(\":sub-b:use\")"));
        assert!(pair.kotlin_fix.contains("mustRunAfter(\":sub-a:gen\")"));
        assert!(pair.groovy_fix.contains("tasks.named(':sub-b:use')"));
        assert!(pair.groovy_fix.contains("mustRunAfter(':sub-a:gen')"));
        assert!(report.lazy_config_note.contains("TaskProvider"));
        assert!(report.runs_executed <= 12);
    }

    #[test]
    fn bisects_six_task_output_hash_divergence_to_exact_two_task_pair() {
        let passing = s(&[
            ":init",
            ":sub-a:gen",
            ":checkstyle",
            ":sub-b:use",
            ":javadoc",
            ":assemble",
        ]);
        let failing = s(&[
            ":assemble",
            ":javadoc",
            ":sub-b:use",
            ":checkstyle",
            ":sub-a:gen",
            ":init",
        ]);

        let report = bisect_task_order_with_eval(&passing, &failing, 50, |order| {
            let gen_idx = order.iter().position(|t| t == ":sub-a:gen");
            let use_idx = order.iter().position(|t| t == ":sub-b:use");
            let deterministic = match (gen_idx, use_idx) {
                (Some(g), Some(u)) => g < u,
                _ => true,
            };
            let mut output_hashes = BTreeMap::new();
            output_hashes.insert(
                "build/libs/app.jar".to_string(),
                if deterministic {
                    "sha256:clean0001".to_string()
                } else {
                    "sha256:dirty9999".to_string()
                },
            );
            Ok(TaskOrderEval {
                passed: true,
                output_hashes,
                excerpt: String::new(),
            })
        })
        .unwrap();

        assert_eq!(report.status, "found_critical_pair");
        assert_eq!(
            report.minimal_subset,
            s(&[":sub-a:gen", ":sub-b:use"])
        );
        assert_eq!(
            report.critical_pass_order,
            s(&[":sub-a:gen", ":sub-b:use"])
        );
        assert_eq!(
            report.critical_fail_order,
            s(&[":sub-b:use", ":sub-a:gen"])
        );
        assert_eq!(
            find_single_adjacent_swap(&report.critical_pass_order, &report.critical_fail_order),
            Some((0, ":sub-a:gen".to_string(), ":sub-b:use".to_string()))
        );
        let pair = report.critical_pair.expect("expected critical_pair");
        assert_eq!(pair.producer_before_in_pass, ":sub-a:gen");
        assert_eq!(pair.consumer_after_in_pass, ":sub-b:use");
        assert!(pair.kotlin_fix.contains("mustRunAfter(\":sub-a:gen\")"));
        assert!(pair.kotlin_fix.contains("TaskProvider"));
    }

    #[test]
    fn ddmin_retains_required_setup_task_when_two_tasks_alone_do_not_reproduce() {
        let passing = s(&[":setup", ":sub-a:gen", ":noise1", ":sub-b:use", ":noise2"]);
        let failing = s(&[":noise2", ":sub-b:use", ":noise1", ":sub-a:gen", ":setup"]);

        let report = bisect_task_order_with_eval(&passing, &failing, 50, |order| {
            let has_setup = order.iter().any(|t| t == ":setup");
            let gen_idx = order.iter().position(|t| t == ":sub-a:gen");
            let use_idx = order.iter().position(|t| t == ":sub-b:use");
            let passed = match (has_setup, gen_idx, use_idx) {
                (true, Some(g), Some(u)) => g < u,
                _ => true,
            };
            Ok(TaskOrderEval {
                passed,
                output_hashes: BTreeMap::new(),
                excerpt: if passed {
                    String::new()
                } else {
                    "conflict with setup".to_string()
                },
            })
        })
        .unwrap();

        assert_eq!(report.status, "found_critical_pair");
        assert!(report.minimal_subset.contains(&":setup".to_string()));
        assert!(report.minimal_subset.contains(&":sub-a:gen".to_string()));
        assert!(report.minimal_subset.contains(&":sub-b:use".to_string()));
        assert_eq!(report.minimal_subset.len(), 3);
        let pair = report.critical_pair.unwrap();
        assert_eq!(pair.producer_before_in_pass, ":sub-a:gen");
        assert_eq!(pair.consumer_after_in_pass, ":sub-b:use");
    }

    #[cfg(unix)]
    #[test]
    fn run_bisect_tasks_invokes_gradlew_with_expected_flags() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        let gradlew = proj.join("gradlew");
        let args_log = proj.join("gradlew-args.log");

        let script = r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> gradlew-args.log
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*)
      order="${arg#-Prewind.taskOrder=}"
      ;;
  esac
done
mkdir -p build/reports/rewind
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
if [[ "$order" == *":sub-b:use"*":sub-a:gen"* ]]; then
  echo "Task :sub-b:use failed because :sub-a:gen ran later" >&2
  exit 1
fi
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let cfg = BisectTasksConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: s(&[":sub-a:gen", ":sub-b:use"]),
            passing_order: Some(s(&[":prep", ":sub-a:gen", ":sub-b:use", ":pkg"])),
            failing_order: Some(s(&[":pkg", ":sub-b:use", ":sub-a:gen", ":prep"])),
            output_files: Vec::new(),
            gradle_args: vec!["--no-configuration-cache".to_string()],
            check_seeds: 4,
            base_seed: 0,
            max_runs: 30,
            ..Default::default()
        };

        let report = run_bisect_tasks(&cfg).unwrap();
        assert_eq!(report.status, "found_critical_pair");
        assert_eq!(report.minimal_subset, s(&[":sub-a:gen", ":sub-b:use"]));
        let pair = report.critical_pair.unwrap();
        assert_eq!(pair.producer_before_in_pass, ":sub-a:gen");
        assert_eq!(pair.consumer_after_in_pass, ":sub-b:use");

        let logged = fs::read_to_string(&args_log).unwrap();
        assert!(logged.contains("-Prewind.taskOrder="));
        assert!(logged.contains("--rerun-tasks"));
        assert!(logged.contains("--no-build-cache"));
        assert!(!logged.contains("--no-daemon"));
        assert!(logged.contains("--max-workers=2"));
        assert!(logged.contains("-Prewind.cleanStaleOutputs=true"));
    }

    #[test]
    fn find_single_adjacent_swap_validates_exact_adjacent_transposition() {
        assert_eq!(
            find_single_adjacent_swap(&s(&[":a", ":b", ":c"]), &s(&[":a", ":c", ":b"])),
            Some((1, ":b".to_string(), ":c".to_string()))
        );
        assert_eq!(
            find_single_adjacent_swap(&s(&[":a", ":b"]), &s(&[":b", ":a"])),
            Some((0, ":a".to_string(), ":b".to_string()))
        );
        assert_eq!(find_single_adjacent_swap(&s(&[":a"]), &s(&[":a"])), None);
        assert_eq!(
            find_single_adjacent_swap(&s(&[":a", ":b", ":c"]), &s(&[":c", ":b", ":a"])),
            None
        );
        assert_eq!(
            find_single_adjacent_swap(&s(&[":a", ":a"]), &s(&[":a", ":a"])),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn bisect_tasks_with_cow_prefix_snapshots_hits_cache_and_isolates_critical_pair() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"cow\"\n").unwrap();
        let gradlew = proj.join("gradlew");
        let log_file = proj.join("invocations.log");

        // Prefix tasks :p1,:p2 write build/prefix-state.txt; suffix tasks :sub-a:gen and :sub-b:use
        // require prefix-state.txt to exist (proving CoW restore + no --rerun-tasks preserves it).
        let script = r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> invocations.log
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*)
      order="${arg#-Prewind.taskOrder=}"
      ;;
  esac
done
mkdir -p build/reports/rewind
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt

case ",$order," in
  *",:p1,"*)
    mkdir -p build
    printf "warmed" > build/prefix-state.txt
    ;;
esac

if [[ ",$order," == *",:sub-b:use,"* ]]; then
  if [ ! -f build/prefix-state.txt ]; then
    echo "missing build/prefix-state.txt during suffix run" >&2
    exit 1
  fi
fi

if [[ "$order" == *":sub-b:use"*":sub-a:gen"* ]]; then
  echo "Task :sub-b:use failed because :sub-a:gen ran later" >&2
  exit 1
fi
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let cfg = BisectTasksConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: s(&[":p1", ":p2", ":sub-a:gen", ":sub-b:use", ":post"]),
            passing_order: Some(s(&[":p1", ":p2", ":sub-a:gen", ":sub-b:use", ":post"])),
            failing_order: Some(s(&[":p1", ":p2", ":post", ":sub-b:use", ":sub-a:gen"])),
            output_files: Vec::new(),
            gradle_args: Vec::new(),
            check_seeds: 2,
            base_seed: 0,
            max_runs: 30,
            snapshot: SnapshotRunConfig {
                mode: SnapshotMode::Turbo,
                threshold_steps: Some(1),
                ..Default::default()
            },
        };

        let report = run_bisect_tasks(&cfg).unwrap();
        assert_eq!(report.status, "found_critical_pair");
        let pair = report.critical_pair.expect("expected critical pair");
        assert_eq!(pair.producer_before_in_pass, ":sub-a:gen");
        assert_eq!(pair.consumer_after_in_pass, ":sub-b:use");

        let stats = report.snapshot_stats.expect("expected snapshot_stats");
        assert!(stats.prefix_hits > 0, "expected prefix_hits > 0, got {stats:?}");
        assert!(
            stats.suffix_only_runs > 0,
            "expected suffix_only_runs > 0, got {stats:?}"
        );
        assert!(stats.cow_clones > 0, "expected cow_clones > 0, got {stats:?}");

        // Verify clean prefix runs passed -Prewind.turboPrefixUntilStep and --rerun-tasks,
        // while suffix-only runs omitted --rerun-tasks so CoW-restored build/ stayed intact.
        let logged = fs::read_to_string(&log_file).unwrap();
        let prefix_lines: Vec<&str> = logged
            .lines()
            .filter(|l| l.contains("-Prewind.turboPrefixUntilStep="))
            .collect();
        let suffix_lines: Vec<&str> = logged
            .lines()
            .filter(|l| !l.contains("-Prewind.turboPrefixUntilStep="))
            .collect();
        assert!(!prefix_lines.is_empty());
        assert!(suffix_lines.len() >= stats.suffix_only_runs);
        for line in prefix_lines {
            assert!(
                line.contains("--rerun-tasks"),
                "clean prefix run missing --rerun-tasks: {line}"
            );
            assert!(
                line.contains("--build-cache") && line.contains("--init-script"),
                "Turbo prefix run missing warm --build-cache --init-script: {line}"
            );
            assert!(
                !line.contains("--no-build-cache"),
                "Turbo prefix run unexpectedly had --no-build-cache: {line}"
            );
        }
        for line in suffix_lines {
            assert!(
                !line.contains("--rerun-tasks"),
                "suffix run unexpectedly had --rerun-tasks: {line}"
            );
            assert!(
                line.contains("--build-cache") && line.contains("--init-script"),
                "Turbo suffix run missing warm --build-cache --init-script: {line}"
            );
            assert!(
                !line.contains("--no-build-cache"),
                "Turbo suffix run unexpectedly had --no-build-cache: {line}"
            );
        }
    }

    #[test]
    fn active_task_order_bin_roundtrip_and_raii_cleanup() {
        use tempfile::tempdir;

        let order = s(&[":app:compileKotlin", ":lib:generateSources", ":app:jar"]);
        let seed = 0x0102_0304_0506_0708_u64;
        let bytes = encode_active_task_order_bin(seed, &order);

        assert_eq!(&bytes[0..8], b"RWTO0001");
        assert_eq!(u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]), 1);
        assert_eq!(
            u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            0
        );
        assert_eq!(
            u64::from_le_bytes([
                bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22],
                bytes[23],
            ]),
            seed
        );
        assert_eq!(
            u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]),
            3
        );

        let (decoded_seed, decoded_order) = decode_active_task_order_bin(&bytes).unwrap();
        assert_eq!(decoded_seed, seed);
        assert_eq!(decoded_order, order);

        assert!(decode_active_task_order_bin(&bytes[..12]).is_err());
        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(decode_active_task_order_bin(&bad_magic).is_err());

        let dir = tempdir().unwrap();
        let bin_path = dir.path().join(ACTIVE_TASK_ORDER_BIN_REL);
        {
            let guard = ActiveTaskOrderFileGuard::write(dir.path(), 42, &order).unwrap();
            assert_eq!(guard.path(), bin_path.as_path());
            assert!(bin_path.is_file());
            let disk_bytes = fs::read(&bin_path).unwrap();
            let (disk_seed, disk_order) = decode_active_task_order_bin(&disk_bytes).unwrap();
            assert_eq!(disk_seed, 42);
            assert_eq!(disk_order, order);
        }
        assert!(!bin_path.exists());
    }

    #[test]
    fn clone_dir_cow_clones_nested_tree_and_replaces_existing_destination() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");

        fs::create_dir_all(src.join("a/b")).unwrap();
        fs::write(src.join("root.txt"), "root-v1").unwrap();
        fs::write(src.join("a/b/nested.txt"), "nested-v1").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("root.txt", src.join("link.txt")).unwrap();

        // Pre-populate dst with stale data that clone_dir_cow must replace cleanly.
        fs::create_dir_all(dst.join("stale_dir")).unwrap();
        fs::write(dst.join("stale_dir/old.txt"), "stale").unwrap();

        let method = clone_dir_cow(&src, &dst).unwrap();
        assert!(matches!(
            method,
            CowCloneMethod::MacosClonefile
                | CowCloneMethod::LinuxFiclone
                | CowCloneMethod::RecursiveCopy
        ));
        assert!(!dst.join("stale_dir").exists());
        assert_eq!(fs::read_to_string(dst.join("root.txt")).unwrap(), "root-v1");
        assert_eq!(
            fs::read_to_string(dst.join("a/b/nested.txt")).unwrap(),
            "nested-v1"
        );
        #[cfg(unix)]
        {
            let target = fs::read_link(dst.join("link.txt")).unwrap();
            assert_eq!(target, PathBuf::from("root.txt"));
        }

        // Mutating dst must not affect src (CoW isolation).
        fs::write(dst.join("root.txt"), "mutated").unwrap();
        assert_eq!(fs::read_to_string(src.join("root.txt")).unwrap(), "root-v1");
    }

    #[test]
    fn io_overlap_prefilter_discovers_hermeticity_and_task_io_pairs_and_shortcuts_ddmin() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();

        fs::create_dir_all(proj.join(".rewind")).unwrap();
        fs::write(
            proj.join(".rewind/hermeticity-report.json"),
            r#"{
  "taskOverlaps": [
    { "taskA": ":noise-a", "taskB": ":noise-b" }
  ]
}"#,
        )
        .unwrap();

        fs::create_dir_all(proj.join("build/reports/rewind/task-io")).unwrap();
        fs::write(
            proj.join("build/reports/rewind/task-io/gen.json"),
            r#"{
  "taskPath": ":sub-a:gen",
  "readFiles": [],
  "writtenFiles": ["./build/generated/out.txt"]
}"#,
        )
        .unwrap();

        fs::create_dir_all(proj.join("sub/build/reports/rewind/task-io")).unwrap();
        fs::write(
            proj.join("sub/build/reports/rewind/task-io/use.json"),
            r#"{
  "taskPath": ":sub-b:use",
  "readFiles": ["build/generated"],
  "writtenFiles": []
}"#,
        )
        .unwrap();

        let pairs = discover_io_overlap_candidate_pairs(proj);
        assert!(pairs.contains(&(":noise-a".to_string(), ":noise-b".to_string())));
        assert!(pairs.contains(&(":sub-a:gen".to_string(), ":sub-b:use".to_string())));

        let passing = s(&[
            ":t1",
            ":t2",
            ":sub-a:gen",
            ":t3",
            ":t4",
            ":t5",
            ":sub-b:use",
            ":t6",
            ":noise-a",
            ":noise-b",
        ]);
        let failing = s(&[
            ":t6",
            ":sub-b:use",
            ":t5",
            ":t4",
            ":t3",
            ":sub-a:gen",
            ":t2",
            ":t1",
            ":noise-a",
            ":noise-b",
        ]);

        // Only :sub-a:gen vs :sub-b:use is inverted (:noise-a/:noise-b stay in same order).
        let filtered = prefilter_candidate_pairs_for_orders(&passing, &failing, &pairs);
        assert_eq!(
            filtered,
            vec![(":sub-a:gen".to_string(), ":sub-b:use".to_string())]
        );

        let report = bisect_task_order_with_overlap_prefilter(
            &passing,
            &failing,
            &pairs,
            40,
            |order| {
                let gen_idx = order.iter().position(|t| t == ":sub-a:gen");
                let use_idx = order.iter().position(|t| t == ":sub-b:use");
                let passed = match (gen_idx, use_idx) {
                    (Some(g), Some(u)) => g < u,
                    _ => true,
                };
                Ok(TaskOrderEval {
                    passed,
                    output_hashes: BTreeMap::new(),
                    excerpt: if passed {
                        String::new()
                    } else {
                        "missing generated file".to_string()
                    },
                })
            },
        )
        .unwrap();

        assert_eq!(report.status, "found_critical_pair");
        assert_eq!(report.runs_executed, 4);
        assert_eq!(report.minimal_subset, s(&[":sub-a:gen", ":sub-b:use"]));
        assert_eq!(
            report.critical_pass_order,
            s(&[":sub-a:gen", ":sub-b:use"])
        );
        assert_eq!(
            report.critical_fail_order,
            s(&[":sub-b:use", ":sub-a:gen"])
        );
        let pair = report.critical_pair.unwrap();
        assert_eq!(pair.producer_before_in_pass, ":sub-a:gen");
        assert_eq!(pair.consumer_after_in_pass, ":sub-b:use");
    }

    #[cfg(unix)]
    #[test]
    fn warm_daemon_default_omits_no_daemon_and_falls_back_on_daemon_crash() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");
        let args_log = proj.join("gradlew-args.log");

        let script = r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> gradlew-args.log
has_no_daemon=0
for arg in "$@"; do
  if [ "$arg" = "--no-daemon" ]; then
    has_no_daemon=1
  fi
done
if [ "$has_no_daemon" -eq 0 ]; then
  echo "Gradle build daemon disappeared unexpectedly" >&2
  exit 1
fi
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let order = s(&[":a", ":b"]);
        let eval = execute_gradle_with_task_control(
            proj,
            &gradlew,
            &order,
            &[],
            &[],
            Some(&order),
            None,
            None,
        )
        .unwrap();

        assert!(eval.passed);
        let logged = fs::read_to_string(&args_log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2, "expected initial warm attempt + --no-daemon retry: {logged}");
        assert!(
            !lines[0].contains("--no-daemon"),
            "initial attempt should omit --no-daemon: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("--no-daemon"),
            "fallback retry should pass --no-daemon: {}",
            lines[1]
        );
    }

    #[cfg(unix)]
    #[test]
    fn config_cache_mode_uses_sorted_tasks_and_control_flag_for_real_gradle_project() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");
        let args_log = proj.join("gradlew-args.log");
        let captured_bin = proj.join("captured-order.bin");

        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();

        let script = r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> gradlew-args.log
if [ ! -f .rewind/active-task-order.bin ]; then
  echo "missing .rewind/active-task-order.bin during execution" >&2
  exit 1
fi
cp .rewind/active-task-order.bin captured-order.bin
mkdir -p build/reports/rewind
printf ':z:task\tSUCCESS\n:a:task\tSUCCESS\n:m:task\tSUCCESS\n' > build/reports/rewind/task-order.txt
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let order = s(&[":z:task", ":a:task", ":m:task"]);
        let eval = execute_gradle_with_task_control(
            proj,
            &gradlew,
            &order,
            &[],
            &[],
            Some(&order),
            Some(77),
            None,
        )
        .unwrap();

        assert!(eval.passed);
        assert!(
            !proj.join(ACTIVE_TASK_ORDER_BIN_REL).exists(),
            "active-task-order.bin must be cleaned up after completion"
        );

        let bin_bytes = fs::read(&captured_bin).unwrap();
        let (decoded_seed, decoded_order) = decode_active_task_order_bin(&bin_bytes).unwrap();
        assert_eq!(decoded_seed, 77);
        assert_eq!(decoded_order, order);

        let logged = fs::read_to_string(&args_log).unwrap();
        assert!(logged.contains(":a:task :m:task :z:task"), "expected sorted tasks: {logged}");
        assert!(logged.contains("--configuration-cache"), "expected --configuration-cache: {logged}");
        assert!(logged.contains("-Prewind.taskOrderControl=true"), "expected taskOrderControl: {logged}");
        assert!(logged.contains("-Prewind.taskOrderSeed=77"), "expected taskOrderSeed=77: {logged}");
        assert!(!logged.contains("-Prewind.taskOrder="), "CC mode must not pass -Prewind.taskOrder=: {logged}");
        assert!(!logged.contains("--no-daemon"), "warm daemon default must omit --no-daemon: {logged}");    }

    #[cfg(unix)]
    #[test]
    fn explicit_order_runs_inject_rewind_init_script_only_into_gradle_projects() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let home = dir.path().join("rh");
        fs::create_dir_all(home.join("gradle")).unwrap();
        fs::create_dir_all(home.join("lib")).unwrap();
        let script_path = home.join("gradle/rewind-init.gradle.kts");
        fs::write(&script_path, "// rewind init").unwrap();
        fs::write(home.join("lib/rewind-gradle-plugin.jar"), b"PK").unwrap();
        let script_path = fs::canonicalize(&script_path).unwrap();
        let roots = InitScriptLookupRoots {
            rewind_home: Some(home),
            ..Default::default()
        };

        let gradlew = proj.join("gradlew");
        // Records the requested order as executed, unless `forced-order` says otherwise or
        // `no-plugin` exists (then no task-order.txt is written).
        fs::write(
            &gradlew,
            r#"#!/bin/sh
echo "$*" >> args.log
order=""
for arg in "$@"; do
  case "$arg" in
    -Prewind.taskOrder=*) order="${arg#-Prewind.taskOrder=}" ;;
  esac
done
[ -f forced-order ] && order=$(cat forced-order)
if [ ! -f no-plugin ]; then
  mkdir -p build/reports/rewind
  printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
fi
exit 0
"#,
        )
        .unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let order = s(&[":a", ":b"]);
        let opts = TaskControlOptions {
            configuration_cache: Some(false),
            ..Default::default()
        };
        // `execute_gradle_with_task_control_roots` returns the eval plus effective CC mode.
        let run = |gradle_args: &[String]| -> Vec<String> {
            let _ = fs::remove_file(proj.join("args.log"));
            let (eval, _) = execute_gradle_with_task_control_roots(
                &proj, &gradlew, &order, gradle_args, &[], Some(&order), None, None, opts, &roots,
            )
            .unwrap();
            assert!(eval.passed);
            fs::read_to_string(proj.join("args.log"))
                .unwrap()
                .split_whitespace()
                .map(str::to_string)
                .collect()
        };
        let count_i = |argv: &[String]| argv.iter().filter(|a| *a == "-I").count();

        // Not a Gradle project: nothing injected.
        let argv = run(&[]);
        assert_eq!(count_i(&argv), 0, "{argv:?}");
        assert!(argv.contains(&"-Prewind.taskOrder=:a,:b".to_string()));

        // Real Gradle project without dev.rewind.jvm: the resolved init script is injected.
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        let argv = run(&[]);
        assert_eq!(count_i(&argv), 1, "{argv:?}");
        let i = argv.iter().position(|a| a == "-I").unwrap();
        assert_eq!(argv[i + 1], script_path.display().to_string());

        // The user's own rewind-init script wins.
        let user = vec!["-I".to_string(), "/opt/x/rewind-init.gradle.kts".to_string()];
        let argv = run(&user);
        assert_eq!(count_i(&argv), 1, "{argv:?}");
        assert!(argv.contains(&"/opt/x/rewind-init.gradle.kts".to_string()));
        assert!(argv.contains(&"-Prewind.cleanStaleOutputs=true".to_string()));

        // Gradle ran the requested tasks in another order: inconclusive, never a pass/fail result.
        let run_err = || {
            execute_gradle_with_task_control_roots(
                &proj, &gradlew, &order, &[], &[], Some(&order), None, None, opts, &roots,
            )
            .unwrap_err()
        };
        fs::write(proj.join("forced-order"), ":x,:b,:a").unwrap();
        let err = run_err();
        let not_enforced = err.downcast_ref::<OrderNotEnforced>().expect("order_not_enforced");
        assert_eq!(not_enforced.requested, order);
        assert_eq!(not_enforced.executed, s(&[":b", ":a"]));
        assert!(err.to_string().starts_with("order_not_enforced:"), "{err}");
        assert!(err.to_string().contains(":a :b") && err.to_string().contains(":b :a"));
        // Partial log on a passing build must be rejected as OrderNotEnforced (RT-07).
        fs::write(proj.join("forced-order"), ":a").unwrap();
        let err = run_err();
        let partial_pass = err.downcast_ref::<OrderNotEnforced>().expect("partial pass rejected");
        assert!(partial_pass.passed);
        assert_eq!(partial_pass.executed, s(&[":a"]));
        // Empty / header-only log on a passing build must also be rejected (RT-07).
        fs::write(proj.join("forced-order"), "").unwrap();
        let err = run_err();
        let empty_pass = err.downcast_ref::<OrderNotEnforced>().expect("empty pass rejected");
        assert!(empty_pass.executed.is_empty());
        fs::remove_file(proj.join("forced-order")).unwrap();

        // No task-order.txt on a real Gradle project: not verified.
        fs::write(proj.join("no-plugin"), "").unwrap();
        fs::remove_dir_all(proj.join("build")).unwrap();
        let err = run_err();
        assert!(err.downcast_ref::<OrderNotVerified>().is_some(), "{err}");
        assert!(err.to_string().starts_with("not_verified:"), "{err}");
        fs::remove_file(proj.join("no-plugin")).unwrap();

        // The build applies the plugin itself.
        fs::write(proj.join("build.gradle.kts"), "plugins { id(\"dev.rewind.jvm\") }\n").unwrap();
        assert_eq!(count_i(&run(&[])), 0);
    }

    #[test]
    fn verify_executed_task_order_enforces_passed_vs_failed_prefix_rules() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        fs::create_dir_all(proj.join("build/reports/rewind")).unwrap();
        let report_path = proj.join("build/reports/rewind/task-order.txt");
        let requested = s(&[":a", ":b", ":c"]);

        // Passing build requires ALL requested tasks in order.
        fs::write(&report_path, ":a\tSUCCESS\n:b\tSUCCESS\n:c\tSUCCESS\n").unwrap();
        verify_executed_task_order(proj, &requested, true).unwrap();

        // Partial log on passing build -> rejected.
        fs::write(&report_path, ":a\tSUCCESS\n:b\tSUCCESS\n").unwrap();
        assert!(verify_executed_task_order(proj, &requested, true)
            .unwrap_err()
            .downcast_ref::<OrderNotEnforced>()
            .is_some());

        // Header-only or empty log on passing AND failing build -> rejected.
        fs::write(&report_path, "# rewind task order seed=1\n\n").unwrap();
        assert!(verify_executed_task_order(proj, &requested, true)
            .unwrap_err()
            .downcast_ref::<OrderNotEnforced>()
            .is_some());
        assert!(verify_executed_task_order(proj, &requested, false)
            .unwrap_err()
            .downcast_ref::<OrderNotEnforced>()
            .is_some());

        // Failing build accepts non-empty valid prefix up to failure point.
        fs::write(&report_path, "# rewind task order seed=1\n:a\tSUCCESS\n:b\tFAILED\n").unwrap();
        verify_executed_task_order(proj, &requested, false).unwrap();
        fs::write(&report_path, ":a\tFAILED\n").unwrap();
        verify_executed_task_order(proj, &requested, false).unwrap();

        // Failing build rejects non-prefix (skipped :a, or skipped :b, or wrong order).
        fs::write(&report_path, ":b\tFAILED\n").unwrap();
        assert!(verify_executed_task_order(proj, &requested, false)
            .unwrap_err()
            .downcast_ref::<OrderNotEnforced>()
            .is_some());
        fs::write(&report_path, ":a\tSUCCESS\n:c\tFAILED\n").unwrap();
        assert!(verify_executed_task_order(proj, &requested, false)
            .unwrap_err()
            .downcast_ref::<OrderNotEnforced>()
            .is_some());
        fs::write(&report_path, ":b\tSUCCESS\n:a\tFAILED\n").unwrap();
        assert!(verify_executed_task_order(proj, &requested, false)
            .unwrap_err()
            .downcast_ref::<OrderNotEnforced>()
            .is_some());
    }

    #[test]
    fn clean_all_gradle_build_dirs_removes_root_buildsrc_and_subproject_builds_only() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join("build/outputs")).unwrap();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.join("build/outputs/root.jar"), "stale").unwrap();
        fs::create_dir_all(proj.join("buildSrc/build/libs")).unwrap();
        fs::write(proj.join("buildSrc/build/libs/buildSrc.jar"), "stale").unwrap();
        fs::create_dir_all(proj.join("buildSrc/src/main/kotlin")).unwrap();
        fs::write(proj.join("buildSrc/src/main/kotlin/Plugin.kt"), "class P").unwrap();
        fs::create_dir_all(proj.join("sub-a/build")).unwrap();
        fs::write(proj.join("sub-a/build.gradle.kts"), "// sub-a").unwrap();
        fs::write(proj.join("sub-a/build/gen.txt"), "stale").unwrap();
        fs::create_dir_all(proj.join("nested/sub-b/build/classes")).unwrap();
        fs::write(proj.join("nested/sub-b/build.gradle"), "// sub-b").unwrap();
        fs::write(proj.join("nested/sub-b/build/classes/App.class"), "stale").unwrap();

        // Source packages named `build` and non-Gradle directories named `build` must NEVER be deleted.
        fs::create_dir_all(proj.join("src/main/java/com/example/build")).unwrap();
        fs::write(
            proj.join("src/main/java/com/example/build/BuildConfig.java"),
            "package com.example.build; public class BuildConfig {}",
        )
        .unwrap();
        fs::create_dir_all(proj.join("sub-a/src/main/java/com/example/build")).unwrap();
        fs::write(
            proj.join("sub-a/src/main/java/com/example/build/BuildConfig.java"),
            "package com.example.build; public class BuildConfig {}",
        )
        .unwrap();
        fs::create_dir_all(proj.join("fixtures/non_gradle/build")).unwrap();
        fs::write(proj.join("fixtures/non_gradle/build/keep.txt"), "keep-non-gradle").unwrap();

        // Protected directories and source trees must never be touched.
        fs::create_dir_all(proj.join(".gradle/build")).unwrap();
        fs::write(proj.join(".gradle/build/cache.bin"), "keep").unwrap();
        fs::create_dir_all(proj.join(".git/build")).unwrap();
        fs::write(proj.join(".git/build/ref"), "keep").unwrap();
        fs::create_dir_all(proj.join(".rewind/build")).unwrap();
        fs::write(proj.join(".rewind/build/order.bin"), "keep").unwrap();
        fs::create_dir_all(proj.join(".rewind-rt/build")).unwrap();
        fs::write(proj.join(".rewind-rt/build/state.json"), "keep").unwrap();
        fs::create_dir_all(proj.join("node_modules/pkg/build")).unwrap();
        fs::write(proj.join("node_modules/pkg/build/index.js"), "keep").unwrap();
        fs::create_dir_all(proj.join("target/build")).unwrap();
        fs::write(proj.join("target/build/artifact"), "keep").unwrap();
        fs::create_dir_all(proj.join("src/main/java")).unwrap();
        fs::write(proj.join("src/main/java/App.java"), "class App {}").unwrap();

        #[cfg(unix)]
        let external_build = {
            let ext = dir.path().join("external");
            fs::create_dir_all(ext.join("build")).unwrap();
            fs::write(ext.join("build/keep.txt"), "external").unwrap();
            std::os::unix::fs::symlink(&ext, proj.join("linked-sub")).unwrap();
            let ext_build = dir.path().join("external-build");
            fs::create_dir_all(&ext_build).unwrap();
            fs::write(ext_build.join("keep.txt"), "external-build").unwrap();
            fs::create_dir_all(proj.join("linked-build-holder")).unwrap();
            std::os::unix::fs::symlink(&ext_build, proj.join("linked-build-holder/build"))
                .unwrap();
            (ext.join("build/keep.txt"), ext_build.join("keep.txt"))
        };

        let removed = clean_all_gradle_build_dirs(&proj).unwrap();
        assert_eq!(removed, 4);
        assert!(!proj.join("build").exists());
        assert!(!proj.join("buildSrc/build").exists());
        assert!(!proj.join("sub-a/build").exists());
        assert!(!proj.join("nested/sub-b/build").exists());

        assert!(proj.join("buildSrc/src/main/kotlin/Plugin.kt").is_file());
        assert!(proj.join("src/main/java/com/example/build/BuildConfig.java").is_file());
        assert!(proj.join("sub-a/src/main/java/com/example/build/BuildConfig.java").is_file());
        assert!(proj.join("fixtures/non_gradle/build/keep.txt").is_file());
        assert!(proj.join(".gradle/build/cache.bin").is_file());
        assert!(proj.join(".git/build/ref").is_file());
        assert!(proj.join(".rewind/build/order.bin").is_file());
        assert!(proj.join(".rewind-rt/build/state.json").is_file());
        assert!(proj.join("node_modules/pkg/build/index.js").is_file());
        assert!(proj.join("target/build/artifact").is_file());
        assert!(proj.join("src/main/java/App.java").is_file());

        #[cfg(unix)]
        {
            assert!(external_build.0.is_file());
            assert!(external_build.1.is_file());
        }
    }

    #[test]
    fn clean_all_gradle_build_dirs_refuses_included_build_or_source_bearing_build_dir() {
        use tempfile::tempdir;

        // 1. Root project whose `build/` is an included Gradle build (`build/build.gradle.kts`,
        //    `build/settings.gradle.kts`, `build/src/...`) must NOT have `build/` removed wholesale,
        //    while its own nested `build/build/outputs` IS safe to clean.
        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj-included");
        fs::create_dir_all(proj.join("build/src/main/kotlin")).unwrap();
        fs::write(
            proj.join("settings.gradle.kts"),
            "rootProject.name = \"demo\"\nincludeBuild(\"build\")\n",
        )
        .unwrap();
        fs::write(proj.join("build/settings.gradle.kts"), "rootProject.name = \"inc\"").unwrap();
        fs::write(proj.join("build/build.gradle.kts"), "// included build logic").unwrap();
        fs::write(
            proj.join("build/src/main/kotlin/Helper.kt"),
            "object Helper {}",
        )
        .unwrap();
        fs::create_dir_all(proj.join("build/build/outputs")).unwrap();
        fs::write(proj.join("build/build/outputs/stale.jar"), "stale").unwrap();

        let removed = clean_all_gradle_build_dirs(&proj).unwrap();
        assert_eq!(removed, 1);
        assert!(proj.join("build/build.gradle.kts").is_file());
        assert!(proj.join("build/settings.gradle.kts").is_file());
        assert!(proj.join("build/src/main/kotlin/Helper.kt").is_file());
        assert!(!proj.join("build/build").exists());

        // 2. Root project whose `build/` contains only `src/` (even without build.gradle) must NOT
        //    be deleted wholesale.
        let proj_src_only = dir.path().join("proj-src-in-build");
        fs::create_dir_all(proj_src_only.join("build/src/main/java")).unwrap();
        fs::write(proj_src_only.join("build.gradle.kts"), "// root").unwrap();
        fs::write(
            proj_src_only.join("build/src/main/java/Keep.java"),
            "class Keep {}",
        )
        .unwrap();

        let removed_src = clean_all_gradle_build_dirs(&proj_src_only).unwrap();
        assert_eq!(removed_src, 0);
        assert!(proj_src_only.join("build/src/main/java/Keep.java").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn config_cache_mode_cleans_subproject_and_buildsrc_stale_outputs_before_exec() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let gradlew = proj.join("gradlew");
        let args_log = proj.join("gradlew-args.log");

        fs::write(
            proj.join("settings.gradle.kts"),
            "rootProject.name = \"multi\"\ninclude(\":sub-a\", \":nested:sub-b\")\n",
        )
        .unwrap();

        // Seed stale outputs in root, buildSrc, and nested subprojects before CC-mode execution.
        fs::create_dir_all(proj.join("build")).unwrap();
        fs::write(proj.join("build/stale.txt"), "root-stale").unwrap();
        fs::create_dir_all(proj.join("buildSrc/build")).unwrap();
        fs::write(proj.join("buildSrc/build/stale.jar"), "buildsrc-stale").unwrap();
        fs::create_dir_all(proj.join("sub-a/build")).unwrap();
        fs::write(proj.join("sub-a/build.gradle.kts"), "// sub-a").unwrap();
        fs::write(proj.join("sub-a/build/stale.txt"), "sub-a-stale").unwrap();
        fs::create_dir_all(proj.join("nested/sub-b/build")).unwrap();
        fs::write(proj.join("nested/sub-b/build.gradle.kts"), "// sub-b").unwrap();
        fs::write(proj.join("nested/sub-b/build/stale.txt"), "sub-b-stale").unwrap();

        let script = r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> gradlew-args.log
for stale in build/stale.txt buildSrc/build/stale.jar sub-a/build/stale.txt nested/sub-b/build/stale.txt sub-a/build/from-prior-run.txt; do
  if [ -e "$stale" ]; then
    echo "stale output survived into Gradle run: $stale" >&2
    exit 1
  fi
done
if [ ! -f .rewind/active-task-order.bin ]; then
  echo "missing .rewind/active-task-order.bin" >&2
  exit 1
fi
mkdir -p build/reports/rewind sub-a/build
printf ':sub-a:gen\tSUCCESS\n:nested:sub-b:use\tSUCCESS\n' > build/reports/rewind/task-order.txt
printf 'produced' > sub-a/build/from-prior-run.txt
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let order = s(&[":sub-a:gen", ":nested:sub-b:use"]);
        let opts = TaskControlOptions {
            configuration_cache: Some(true),
            ..Default::default()
        };

        let first = execute_gradle_with_task_control_options(
            proj,
            &gradlew,
            &order,
            &[],
            &[],
            Some(&order),
            Some(1),
            None,
            opts,
        )
        .unwrap();
        assert!(first.passed, "first CC run failed: {}", first.excerpt);
        assert!(proj.join("sub-a/build/from-prior-run.txt").is_file());

        // Second CC-mode run must also clean outputs left by the first run before invoking Gradle.
        let second = execute_gradle_with_task_control_options(
            proj,
            &gradlew,
            &order,
            &[],
            &[],
            Some(&order),
            Some(2),
            None,
            opts,
        )
        .unwrap();
        assert!(second.passed, "second CC run failed: {}", second.excerpt);

        let logged = fs::read_to_string(&args_log).unwrap();
        assert_eq!(logged.lines().count(), 2);
        for line in logged.lines() {
            assert!(
                line.contains("--configuration-cache"),
                "expected --configuration-cache in CC mode: {line}"
            );
        }
    }

    #[test]
    fn bisect_task_order_reverses_when_passing_fails_and_failing_passes() {
        let supposed_pass = s(&[":b", ":a", ":c"]);
        let supposed_fail = s(&[":c", ":a", ":b"]);
        let mut evaluated = Vec::new();

        let report = bisect_task_order_with_eval(&supposed_pass, &supposed_fail, 20, |order| {
            evaluated.push(order.to_vec());
            let a_idx = order.iter().position(|t| t == ":a");
            let b_idx = order.iter().position(|t| t == ":b");
            let passed = matches!((a_idx, b_idx), (Some(ai), Some(bi)) if ai < bi)
                || a_idx.is_none()
                || b_idx.is_none();
            Ok(TaskOrderEval {
                passed,
                output_hashes: BTreeMap::new(),
                excerpt: if passed {
                    String::new()
                } else {
                    "Execution failed for task ':b'".to_string()
                },
            })
        })
        .unwrap();

        assert!(
            evaluated.contains(&supposed_pass) && evaluated.contains(&supposed_fail),
            "both passing_order and failing_order must be evaluated before classifying: {evaluated:?}"
        );
        assert_eq!(report.status, "found_critical_pair");
        let pair = report.critical_pair.expect("expected swapped critical pair");
        assert_eq!(pair.producer_before_in_pass, ":a");
        assert_eq!(pair.consumer_after_in_pass, ":b");
        assert_eq!(report.critical_pass_order, s(&[":a", ":b"]));
        assert_eq!(report.critical_fail_order, s(&[":b", ":a"]));
    }

    #[test]
    fn bisect_task_order_distinguishes_matching_vs_different_failures_when_both_fail() {
        let ord1 = s(&[":a", ":b"]);
        let ord2 = s(&[":b", ":a"]);

        let different = bisect_task_order_with_eval(&ord1, &ord2, 10, |order| {
            let first = order.first().map(String::as_str).unwrap_or("");
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: format!("Execution failed for task '{first}'"),
            })
        })
        .unwrap();
        assert_eq!(different.status, "different_failures");

        let identical_orders = bisect_task_order_with_eval(&ord1, &ord1, 10, |_| {
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: "Execution failed for task ':a'".to_string(),
            })
        })
        .unwrap();
        assert_eq!(identical_orders.status, "baseline_failed");
        assert_eq!(
            identical_orders.failure_excerpt.as_deref(),
            Some("Execution failed for task ':a'")
        );

        let same_failure = bisect_task_order_with_eval(&ord1, &ord2, 10, |order| {
            let tag = if order[0] == ":a" { "1s" } else { "4s" };
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: format!("Execution failed for task ':compileJava'\nBUILD FAILED in {tag}"),
            })
        })
        .unwrap();
        assert_eq!(same_failure.status, "both_orders_failed");
    }

    #[test]
    fn inversion_interpolation_reconstructs_on_demand_for_large_orders() {
        let n = 400usize;
        let start: Vec<String> = (0..n).map(|i| format!(":t{i:03}")).collect();
        let mut target = start.clone();
        target.reverse();

        let interp = build_inversion_interpolation(&start, &target);
        assert_eq!(interp.len(), n * (n - 1) / 2);
        assert_eq!(interp.state_at(0), start);
        assert_eq!(interp.state_at(interp.len()), target);
        // Adjacent states differ by exactly the single swap at `swap_positions[k]`.
        let mid = interp.len() / 2;
        let s_mid = interp.state_at(mid);
        let s_next = interp.state_at(mid + 1);
        let pos = interp.swap_positions[mid];
        assert_eq!(s_mid[pos], s_next[pos + 1]);
        assert_eq!(s_mid[pos + 1], s_next[pos]);

        // Bisection over the large reversed list isolates the critical adjacent swap cleanly.
        let report = bisect_task_order_with_eval(&start, &target, 128, |order| {
            let p_a = order.iter().position(|t| t == ":t010");
            let p_b = order.iter().position(|t| t == ":t250");
            let passed = matches!((p_a, p_b), (Some(ia), Some(ib)) if ia < ib)
                || p_a.is_none()
                || p_b.is_none();
            Ok(TaskOrderEval {
                passed,
                output_hashes: BTreeMap::new(),
                excerpt: if passed {
                    String::new()
                } else {
                    "missing :t010 before :t250".to_string()
                },
            })
        })
        .unwrap();
        assert_eq!(report.status, "found_critical_pair");
        let pair = report.critical_pair.unwrap();
        assert_eq!(pair.producer_before_in_pass, ":t010");
        assert_eq!(pair.consumer_after_in_pass, ":t250");
        assert_eq!(report.critical_pass_order, s(&[":t010", ":t250"]));
        assert_eq!(report.critical_fail_order, s(&[":t250", ":t010"]));
    }

    #[test]
    fn preserved_file_guard_restores_deleted_file_inside_cleaned_build_dir() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        let proof_path = proj.join("build/reports/rewind/proof.json");
        fs::create_dir_all(proof_path.parent().unwrap()).unwrap();
        fs::write(&proof_path, b"{\"verdict\":\"PROVEN_BUILD_CAUSAL\"}\n").unwrap();

        {
            let _guard = PreservedFileGuard::capture(&proof_path).expect("captured");
            let removed = clean_all_gradle_build_dirs(proj).unwrap();
            assert_eq!(removed, 1);
            assert!(!proof_path.exists());
        }
        assert_eq!(
            fs::read_to_string(&proof_path).unwrap(),
            "{\"verdict\":\"PROVEN_BUILD_CAUSAL\"}\n"
        );

        let custom_path = proj.join("build/custom.json");
        fs::write(&custom_path, b"original").unwrap();
        {
            let mut guard = PreservedFileGuard::capture(&custom_path).expect("captured");
            clean_all_gradle_build_dirs(proj).unwrap();
            fs::create_dir_all(custom_path.parent().unwrap()).unwrap();
            fs::write(&custom_path, b"updated").unwrap();
            guard.disarm();
        }
        assert_eq!(fs::read_to_string(&custom_path).unwrap(), "updated");
    }

    #[test]
    fn r04_bisect_task_order_rejects_unrelated_failures_during_interpolation_and_ddmin() {
        // 1. Midpoint in binary search failing with a DIFFERENT error than failing_order -> `different_failures`.
        let passing = s(&[":prep", ":gen", ":lint", ":use"]);
        let failing = s(&[":use", ":lint", ":gen", ":prep"]);
        let interp_diff = bisect_task_order_with_eval(&passing, &failing, 30, |order| {
            if order == passing.as_slice() {
                return Ok(TaskOrderEval {
                    passed: true,
                    output_hashes: BTreeMap::new(),
                    excerpt: String::new(),
                });
            }
            if order == failing.as_slice() {
                return Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "NoSuchFileException: missing build/gen.txt".to_string(),
                });
            }
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: "TimeoutException: network unreachable".to_string(),
            })
        })
        .unwrap();
        assert_eq!(interp_diff.status, "different_failures");
        assert!(interp_diff.critical_pair.is_none());

        // 2. ddmin subset reduction must reject subsets whose failing order fails with a
        // DIFFERENT error (retaining `:setup` so `:use` reproduces the original failure).
        let dd_pass = s(&[":setup", ":gen", ":noise", ":use"]);
        let dd_fail = s(&[":use", ":noise", ":gen", ":setup"]);
        let dd_report = bisect_task_order_with_eval(&dd_pass, &dd_fail, 60, |order| {
            let has_setup = order.iter().any(|t| t == ":setup");
            let gen_idx = order.iter().position(|t| t == ":gen");
            let use_idx = order.iter().position(|t| t == ":use");
            if !has_setup {
                return Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: "NullPointerException: :setup task missing".to_string(),
                });
            }
            let passed = matches!((gen_idx, use_idx), (Some(g), Some(u)) if g < u);
            Ok(TaskOrderEval {
                passed,
                output_hashes: BTreeMap::new(),
                excerpt: if passed {
                    String::new()
                } else {
                    "NoSuchFileException: missing build/gen.txt".to_string()
                },
            })
        })
        .unwrap();
        assert_eq!(dd_report.status, "found_critical_pair");
        assert_eq!(dd_report.minimal_subset, s(&[":setup", ":gen", ":use"]));
        let pair = dd_report.critical_pair.unwrap();
        assert_eq!(pair.producer_before_in_pass, ":gen");
        assert_eq!(pair.consumer_after_in_pass, ":use");
    }

    #[cfg(unix)]
    #[test]
    fn non_gradle_project_never_deletes_build_dir_in_bisect_tasks_or_clean() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let keep_file = proj.join("build/keep.txt");
        fs::create_dir_all(keep_file.parent().unwrap()).unwrap();
        fs::write(&keep_file, "important-user-data").unwrap();

        let gradlew = proj.join("gradlew");
        fs::write(&gradlew, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        // Direct clean_all_gradle_build_dirs refuses outside a real Gradle project.
        let clean_err = clean_all_gradle_build_dirs(proj).unwrap_err();
        assert!(clean_err.to_string().contains("real Gradle project"), "{clean_err}");
        assert!(keep_file.is_file());

        // execute_gradle_with_task_control_roots without settings.gradle/build.gradle must not delete build/.
        let order = s(&[":a", ":b"]);
        execute_gradle_with_task_control(proj, &gradlew, &order, &[], &[], Some(&order), None, None)
            .unwrap();
        assert!(keep_file.is_file());

        // run_bisect_tasks rejects bare gradlew outside a real Gradle project and leaves build/ untouched.
        let cfg = BisectTasksConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: order.clone(),
            passing_order: Some(s(&[":a", ":b"])),
            failing_order: Some(s(&[":b", ":a"])),
            ..Default::default()
        };
        let err = run_bisect_tasks(&cfg).unwrap_err();
        assert!(err.to_string().contains("not a real Gradle project"), "{err}");
        assert!(keep_file.is_file());
    }

    #[test]
    fn overlap_prefilter_runs_full_baselines_and_matches_divergent_paths_and_failures() {
        let passing = s(&[":prep", ":gen", ":lint", ":use"]);
        let failing = s(&[":use", ":lint", ":gen", ":prep"]);
        let pairs = vec![(":gen".to_string(), ":use".to_string())];

        // 1. Both full-order baselines fail with the same failure -> `both_orders_failed`,
        // even though isolated [:gen, :use] would appear to diverge/pass!
        let mut evaluated_orders = Vec::new();
        let both_fail = bisect_task_order_with_overlap_prefilter(
            &passing,
            &failing,
            &pairs,
            20,
            |order| {
                evaluated_orders.push(order.to_vec());
                if order.len() == 4 {
                    Ok(TaskOrderEval {
                        passed: false,
                        output_hashes: BTreeMap::new(),
                        excerpt: "Execution failed for task ':prep'".to_string(),
                    })
                } else {
                    Ok(TaskOrderEval {
                        passed: order == [":gen", ":use"],
                        output_hashes: BTreeMap::new(),
                        excerpt: "missing generated file".to_string(),
                    })
                }
            },
        )
        .unwrap();
        assert_eq!(both_fail.status, "both_orders_failed");
        assert_eq!(evaluated_orders, vec![passing.clone(), failing.clone()]);

        // 2. Pair fails with an UNRELATED failure identity -> prefilter rejects it and falls
        // through to bisection, avoiding false attribution.
        let unrelated_pair = bisect_task_order_with_overlap_prefilter(
            &passing,
            &failing,
            &pairs,
            30,
            |order| {
                if order == [":use", ":gen"] {
                    return Ok(TaskOrderEval {
                        passed: false,
                        output_hashes: BTreeMap::new(),
                        excerpt: "OutOfMemoryError in standalone pair".to_string(),
                    });
                }
                let g = order.iter().position(|t| t == ":gen");
                let u = order.iter().position(|t| t == ":use");
                let ok = matches!((g, u), (Some(gi), Some(ui)) if gi < ui);
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "NoSuchFileException: build/gen.txt".to_string()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(unrelated_pair.status, "found_critical_pair");
        // Fallback bisection included additional context tasks so it did not accept bad [:use, :gen].
        assert!(unrelated_pair.minimal_subset.len() > 2);

        // 3. Unrelated output-path divergence in hash mode is rejected by divergent_output_paths match.
        let mut h_pass = BTreeMap::new();
        h_pass.insert("build/a.jar".to_string(), "1".to_string());
        h_pass.insert("build/b.jar".to_string(), "1".to_string());
        let mut h_fail = h_pass.clone();
        h_fail.insert("build/a.jar".to_string(), "2".to_string());
        let mut h_other = h_pass.clone();
        h_other.insert("build/b.jar".to_string(), "9".to_string());
        assert_eq!(
            divergent_output_paths(&h_pass, &h_fail),
            vec!["build/a.jar".to_string()]
        );
        let e_pass = TaskOrderEval {
            passed: true,
            output_hashes: h_pass,
            excerpt: String::new(),
        };
        let e_fail = TaskOrderEval {
            passed: true,
            output_hashes: h_fail,
            excerpt: String::new(),
        };
        let e_other = TaskOrderEval {
            passed: true,
            output_hashes: h_other,
            excerpt: String::new(),
        };
        assert!(matches_original_build_failure(&e_fail, &e_pass, &e_fail));
        assert!(!matches_original_build_failure(&e_other, &e_pass, &e_fail));
    }

    #[test]
    fn task_order_report_cleared_before_every_retry_and_propagates_non_not_found_errors() {
        use std::os::unix::fs::PermissionsExt;

        // 1. Daemon-crash / CC-fallback retry must not inherit a stale task-order report from an
        //    earlier failed attempt (both when clean is disabled and during retry transitions).
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.join("build.gradle.kts"), "").unwrap();

        let attempts_file = proj.join("attempts.txt");
        let gradlew = proj.join("gradlew");
        fs::write(
            &gradlew,
            format!(
                r#"#!/bin/sh
n=$(cat "{attempts}" 2>/dev/null || echo 0)
n=$((n + 1))
printf '%s' "$n" > "{attempts}"
if [ "$n" -eq 1 ]; then
  mkdir -p build/reports/rewind
  printf ':a\n:b\n' > build/reports/rewind/task-order.txt
  echo "Gradle build daemon disappeared unexpectedly" >&2
  exit 1
fi
# Retry passes without running the rewind plugin or writing task-order.txt
exit 0
"#,
                attempts = attempts_file.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let cfg = BisectTasksConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: s(&[":a", ":b"]),
            passing_order: Some(s(&[":a", ":b"])),
            failing_order: Some(s(&[":b", ":a"])),
            ..Default::default()
        };
        let err = execute_gradle_task_order_with_snapshot_control(
            proj,
            &gradlew,
            &cfg,
            &cfg.tasks,
            false,
        )
        .unwrap_err();
        assert!(
            err.downcast_ref::<OrderNotVerified>().is_some(),
            "retry must fail as OrderNotVerified rather than reading stale attempt report: {err:#}"
        );
        assert_eq!(fs::read_to_string(&attempts_file).unwrap(), "2");

        // 2. Also verify CC-fallback retry in `execute_gradle_with_task_control_options`.
        fs::write(&attempts_file, "0").unwrap();
        fs::write(
            &gradlew,
            format!(
                r#"#!/bin/sh
n=$(cat "{attempts}" 2>/dev/null || echo 0)
n=$((n + 1))
printf '%s' "$n" > "{attempts}"
if [ "$n" -eq 1 ]; then
  mkdir -p build/reports/rewind
  printf ':a\n:b\n' > build/reports/rewind/task-order.txt
  echo "Configuration cache problems found in this build" >&2
  exit 1
fi
exit 0
"#,
                attempts = attempts_file.display()
            ),
        )
        .unwrap();
        let err_cc = execute_gradle_with_task_control(
            proj,
            &gradlew,
            &cfg.tasks,
            &["--configuration-cache".to_string()],
            &[],
            Some(&cfg.tasks),
            None,
            None,
        )
        .unwrap_err();
        assert!(
            err_cc.downcast_ref::<OrderNotVerified>().is_some(),
            "CC fallback retry must not inherit stale report: {err_cc:#}"
        );

        // 3. Non-NotFound error removing TASK_ORDER_REPORT_REL must propagate cleanly.
        fs::create_dir_all(proj.join(TASK_ORDER_REPORT_REL)).unwrap();
        let err_perm = execute_gradle_task_order_with_snapshot_control(
            proj,
            &gradlew,
            &cfg,
            &cfg.tasks,
            false,
        )
        .unwrap_err();
        assert!(
            err_perm
                .to_string()
                .contains("failed to remove stale task-order report"),
            "unexpected error for non-NotFound remove_file failure: {err_perm:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn clone_dir_cow_rejects_equal_and_overlapping_paths_before_removal() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("parent/src");
        let sub = src.join("nested");
        let sibling_keep = root.join("parent/keep.txt");
        let src_keep = src.join("data.txt");
        fs::create_dir_all(&sub).unwrap();
        fs::write(&sibling_keep, "keep-sibling").unwrap();
        fs::write(&src_keep, "keep-src").unwrap();
        fs::write(sub.join("inner.txt"), "keep-inner").unwrap();

        let src_link = root.join("src_link");
        symlink(&src, &src_link).unwrap();
        let parent_link = root.join("parent_link");
        symlink(root.join("parent"), &parent_link).unwrap();

        // 1. Equal via symlink, relative `missing/..`, and trailing `missing/..`.
        for candidate in [
            src.join("missing/.."),
            src_link.clone(),
            parent_link.join("src"),
        ] {
            let err = clone_dir_cow(&src, &candidate).unwrap_err().to_string();
            assert!(err.contains("must differ"), "unexpected err: {err}");
        }

        // 2. Destination inside source (direct, non-existent ancestor, via symlink).
        for candidate in [
            sub.clone(),
            src.join("missing/deep/out"),
            src_link.join("child"),
        ] {
            let err = clone_dir_cow(&src, &candidate).unwrap_err().to_string();
            assert!(err.contains("inside source"), "unexpected err: {err}");
        }

        // 3. Destination is ancestor of source (parent, parent via symlink, grandparent via ..).
        for candidate in [
            root.join("parent"),
            parent_link.clone(),
            src.join("../.."),
        ] {
            let err = clone_dir_cow(&src, &candidate).unwrap_err().to_string();
            assert!(err.contains("ancestor of source"), "unexpected err: {err}");
        }

        // None of the existing files or directories were deleted before rejection.
        assert_eq!(fs::read_to_string(&sibling_keep).unwrap(), "keep-sibling");
        assert_eq!(fs::read_to_string(&src_keep).unwrap(), "keep-src");
        assert_eq!(
            fs::read_to_string(sub.join("inner.txt")).unwrap(),
            "keep-inner"
        );
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_task_order_evaluations_do_not_clobber_active_task_order_bin() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path();
        fs::write(proj.join("settings.gradle"), "rootProject.name = 'demo'\n").unwrap();
        fs::write(proj.join("build.gradle"), "").unwrap();

        let gradlew = proj.join("gradlew");
        fs::write(
            &gradlew,
            r#"#!/usr/bin/env python3
import os, struct, sys, time

def read_bin():
    with open(".rewind/active-task-order.bin", "rb") as f:
        data = f.read()
    count = struct.unpack_from("<I", data, 24)[0]
    pos = 28
    out = []
    for _ in range(count):
        ln = struct.unpack_from("<I", data, pos)[0]
        pos += 4
        out.append(data[pos:pos+ln].decode("utf-8"))
        pos += ln
    return out

arg_order = []
for a in sys.argv[1:]:
    if a.startswith("-Prewind.taskOrder="):
        arg_order = a.split("=", 1)[1].split(",")

before = read_bin()
time.sleep(0.08)
after = read_bin()
if before != after or (arg_order and before != arg_order):
    sys.stderr.write(f"clobbered active-task-order.bin: before={before} after={after} arg={arg_order}\n")
    sys.exit(1)

os.makedirs("build/reports/rewind", exist_ok=True)
with open("build/reports/rewind/task-order.txt", "w") as out:
    for t in before:
        out.write(t + "\n")
"#,
        )
        .unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let orders = [
            vec![":a".to_string(), ":b".to_string()],
            vec![":b".to_string(), ":a".to_string()],
        ];
        let handles: Vec<_> = orders
            .into_iter()
            .map(|order| {
                let proj_path = proj.to_path_buf();
                let gradlew_path = gradlew.clone();
                std::thread::spawn(move || {
                    execute_gradle_with_task_control(
                        &proj_path,
                        &gradlew_path,
                        &order,
                        &["--no-configuration-cache".to_string()],
                        &[],
                        Some(&order),
                        None,
                        None,
                    )
                })
            })
            .collect();
        for h in handles {
            let eval = h.join().unwrap().unwrap();
            assert!(eval.passed, "concurrent run failed: {}", eval.excerpt);
        }
        assert!(
            !proj.join(ACTIVE_TASK_ORDER_BIN_REL).exists(),
            "control file must be removed after all guards drop"
        );

        // Interprocess check: hold OS flock from a child python process and confirm acquire waits.
        let lock_file = proj.join(".rewind/active-task-order.lock");
        let child = Command::new("python3")
            .args([
                "-c",
                "import fcntl, sys, time\nf = open(sys.argv[1], 'r+')\nfcntl.flock(f, fcntl.LOCK_EX)\nsys.stdout.write('locked\\n')\nsys.stdout.flush()\ntime.sleep(0.15)\n",
                lock_file.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::BufRead;
        let mut child = child;
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "locked");

        let start = std::time::Instant::now();
        let eval = execute_gradle_with_task_control(
            proj,
            &gradlew,
            &[":a".to_string(), ":b".to_string()],
            &["--no-configuration-cache".to_string()],
            &[],
            Some(&[":a".to_string(), ":b".to_string()]),
            None,
            None,
        )
        .unwrap();
        let elapsed = start.elapsed();
        let _ = child.wait();
        assert!(eval.passed);
        assert!(
            elapsed >= std::time::Duration::from_millis(100),
            "ProjectTaskOrderLockGuard must wait for interprocess flock (elapsed={elapsed:?})"
        );
    }

    #[test]
    fn bisect_task_order_reports_baseline_failed_for_identical_silent_failure() {
        let passing = s(&[":a", ":b"]);
        let failing = s(&[":a", ":b"]);

        let report = bisect_task_order_with_eval(&passing, &failing, 10, |_order| {
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        })
        .unwrap();

        assert_eq!(report.status, "baseline_failed");
        assert!(
            report.failure_excerpt.as_deref().is_some_and(|e| !e.is_empty()),
            "silent failure must populate failure_excerpt: {report:?}"
        );
        assert!(
            report.diagnosis.contains("identical order") && report.diagnosis.contains("baseline order failed"),
            "unexpected diagnosis: {}",
            report.diagnosis
        );
    }

    #[test]
    fn snapshot_bisect_charges_budget_per_actual_gradle_invocation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let proj = tempfile::tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "").unwrap();
        fs::create_dir_all(proj.path().join("build")).unwrap();
        let passing = s(&[":p1", ":sub-a:gen", ":sub-b:use"]);
        let failing = s(&[":p1", ":sub-b:use", ":sub-a:gen"]);
        let mut cfg = BisectTasksConfig {
            project_dir: proj.path().display().to_string(),
            tasks: passing.clone(),
            passing_order: Some(passing.clone()),
            failing_order: Some(failing.clone()),
            snapshot: crate::snapshot::SnapshotRunConfig {
                mode: crate::snapshot::SnapshotMode::Turbo,
                threshold_steps: Some(1),
                ..Default::default()
            },
            ..Default::default()
        };

        for max_runs in [1usize, 2, 3] {
            cfg.max_runs = max_runs;
            let eval_calls = Arc::new(AtomicUsize::new(0));
            let eval_calls_ref = Arc::clone(&eval_calls);
            let mut eval_fn = |order: &[String], _clean: bool| {
                eval_calls_ref.fetch_add(1, Ordering::Relaxed);
                let g = order.iter().position(|t| t == ":sub-a:gen");
                let u = order.iter().position(|t| t == ":sub-b:use");
                let passed = match (g, u) {
                    (Some(gi), Some(ui)) => gi < ui,
                    _ => true,
                };
                Ok(TaskOrderEval {
                    passed,
                    output_hashes: BTreeMap::new(),
                    excerpt: if passed {
                        String::new()
                    } else {
                        "conflict".to_string()
                    },
                })
            };

            let report = run_bisect_tasks_with_eval_and_snapshots(
                proj.path(),
                &passing,
                &failing,
                &cfg,
                &mut eval_fn,
            )
            .unwrap();

            let actual = eval_calls.load(Ordering::Relaxed);
            assert!(
                actual <= max_runs,
                "max_runs={max_runs}: executed {actual} Gradle invocations, exceeding budget (report={report:?})"
            );
            assert_eq!(report.runs_executed, actual);
            if max_runs == 1 {
                assert_eq!(actual, 1);
                assert!(report.truncated_by_budget);
                assert_eq!(report.status, "budget_exhausted");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn validate_project_restore_destination_rejects_symlinks_and_parent_traversal() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        let outside = dir.path().join("outside");
        fs::create_dir_all(proj.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.join("sub/build.gradle.kts"), "// sub\n").unwrap();

        let escaped = validate_project_restore_destination(&proj, Path::new("../outside/build"));
        assert!(escaped.is_err());

        let abs = validate_project_restore_destination(&proj, Path::new("/tmp/abs/build"));
        assert!(abs.is_err());

        let backslash = validate_project_restore_destination(&proj, Path::new(r"sub\build"));
        assert!(backslash.is_err());

        symlink(&outside, proj.join("linked_sub")).unwrap();
        let via_symlink_anc =
            validate_project_restore_destination(&proj, Path::new("linked_sub/build"));
        assert!(via_symlink_anc.is_err());

        symlink(&outside, proj.join("linked_leaf")).unwrap();
        let via_symlink_leaf =
            validate_project_restore_destination(&proj, Path::new("linked_leaf"));
        assert!(via_symlink_leaf.is_err());

        let ok = validate_project_restore_destination(&proj, Path::new("sub/build")).unwrap();
        assert_eq!(ok, fs::canonicalize(&proj).unwrap().join("sub/build"));
    }

    #[test]
    fn bisect_task_order_carries_original_divergent_output_paths() {
        let passing = s(&[":init", ":gen", ":use", ":assemble"]);
        let failing = s(&[":assemble", ":use", ":gen", ":init"]);

        let fail_exit_report = bisect_task_order_with_eval(&passing, &failing, 30, |order| {
            let g = order.iter().position(|t| t == ":gen");
            let u = order.iter().position(|t| t == ":use");
            let ok = matches!((g, u), (Some(gi), Some(ui)) if gi < ui);
            let mut output_hashes = BTreeMap::new();
            output_hashes.insert(
                "build/libs/app.jar".to_string(),
                if ok { "sha256:clean" } else { "sha256:dirty" }.to_string(),
            );
            Ok(TaskOrderEval {
                passed: ok,
                output_hashes,
                excerpt: if ok {
                    String::new()
                } else {
                    "Execution failed for task ':use'".to_string()
                },
            })
        })
        .unwrap();
        assert_eq!(fail_exit_report.status, "found_critical_pair");
        assert!(fail_exit_report.divergent_output_paths.is_empty());

        let div_report = bisect_task_order_with_eval(&passing, &failing, 30, |order| {
            let g = order.iter().position(|t| t == ":gen");
            let u = order.iter().position(|t| t == ":use");
            let deterministic = matches!((g, u), (Some(gi), Some(ui)) if gi < ui);
            let mut output_hashes = BTreeMap::new();
            output_hashes.insert(
                "build/libs/app.jar".to_string(),
                if deterministic {
                    "sha256:clean"
                } else {
                    "sha256:dirty"
                }
                .to_string(),
            );
            output_hashes.insert("build/libs/stable.jar".to_string(), "sha256:same".to_string());
            Ok(TaskOrderEval {
                passed: true,
                output_hashes,
                excerpt: String::new(),
            })
        })
        .unwrap();
        assert_eq!(div_report.status, "found_critical_pair");
        assert_eq!(
            div_report.divergent_output_paths,
            vec!["build/libs/app.jar".to_string()]
        );
    }

    #[test]
    fn o_rust_01_preserves_deep_nested_included_build_and_src_and_fails_closed() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        fs::create_dir_all(proj.join("build/tools/sub/src/main/java")).unwrap();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(
            proj.join("build/tools/sub/settings.gradle"),
            "rootProject.name = 'nested-inc'\n",
        )
        .unwrap();
        fs::write(
            proj.join("build/tools/sub/src/main/java/Tool.java"),
            "class Tool {}\n",
        )
        .unwrap();
        fs::create_dir_all(proj.join("build/tools/sub/build/outputs")).unwrap();
        fs::write(
            proj.join("build/tools/sub/build/outputs/stale.jar"),
            "stale",
        )
        .unwrap();

        assert!(is_protected_build_dir(&proj.join("build")));
        let removed = clean_all_gradle_build_dirs(&proj).unwrap();
        assert_eq!(removed, 1);
        assert!(proj.join("build/tools/sub/settings.gradle").is_file());
        assert!(proj
            .join("build/tools/sub/src/main/java/Tool.java")
            .is_file());
        assert!(!proj.join("build/tools/sub/build").exists());

        // Deeply nested `src/` directory without any gradle marker also protects `build/`.
        let proj_src = dir.path().join("proj-deep-src");
        fs::create_dir_all(proj_src.join("build/tools/src")).unwrap();
        fs::write(proj_src.join("build.gradle.kts"), "// root\n").unwrap();
        fs::write(proj_src.join("build/tools/src/Keep.kt"), "object Keep {}\n").unwrap();
        assert!(is_protected_build_dir(&proj_src.join("build")));
        assert_eq!(clean_all_gradle_build_dirs(&proj_src).unwrap(), 0);
        assert!(proj_src.join("build/tools/src/Keep.kt").is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            struct ModeGuard(PathBuf);
            impl Drop for ModeGuard {
                fn drop(&mut self) {
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
                }
            }
            let locked_proj = dir.path().join("proj-locked");
            let locked_sub = locked_proj.join("build/tools/locked");
            fs::create_dir_all(&locked_sub).unwrap();
            fs::write(locked_proj.join("build.gradle.kts"), "// root\n").unwrap();
            fs::write(locked_proj.join("build/keep.txt"), "keep").unwrap();
            fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o000)).unwrap();
            let _guard = ModeGuard(locked_sub.clone());
            if fs::read_dir(&locked_sub).is_err() {
                assert!(
                    is_protected_build_dir(&locked_proj.join("build")),
                    "inspection error must fail closed as protected"
                );
                assert!(
                    clean_all_gradle_build_dirs(&locked_proj).is_err(),
                    "cleanup must fail closed on unreadable nested directory"
                );
                assert!(locked_proj.join("build/keep.txt").is_file());
            }
        }
    }

    #[test]
    fn o_rust_02_validate_project_restore_destination_requires_build_and_owning_gradle_project() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("gradle-proj");
        fs::create_dir_all(proj.join("sub")).unwrap();
        fs::create_dir_all(proj.join("docs")).unwrap();
        fs::create_dir_all(proj.join("buildSrc")).unwrap();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.join("sub/build.gradle.kts"), "// sub\n").unwrap();

        assert!(validate_project_restore_destination(&proj, Path::new("docs")).is_err());
        assert!(validate_project_restore_destination(&proj, Path::new("sub/docs")).is_err());
        assert!(validate_project_restore_destination(&proj, Path::new("src/pkg/build")).is_err());
        assert!(validate_project_restore_destination(&proj, Path::new("docs/build")).is_err());

        assert!(validate_project_restore_destination(&proj, Path::new("build")).is_ok());
        assert!(validate_project_restore_destination(&proj, Path::new(".gradle")).is_ok());
        assert!(validate_project_restore_destination(&proj, Path::new("sub/build")).is_ok());
        assert!(validate_project_restore_destination(&proj, Path::new("buildSrc/build")).is_ok());

        // Existing regular files at destination leaves (including `.gradle`) must be rejected.
        fs::write(proj.join(".gradle"), "not-a-dir").unwrap();
        let err_dot_gradle =
            validate_project_restore_destination(&proj, Path::new(".gradle")).unwrap_err();
        assert!(
            format!("{err_dot_gradle:#}").contains("not a directory"),
            "{err_dot_gradle:#}"
        );
        fs::write(proj.join("build"), "not-a-dir").unwrap();
        assert!(validate_project_restore_destination(&proj, Path::new("build")).is_err());
        fs::write(proj.join("sub/build"), "not-a-dir").unwrap();
        assert!(validate_project_restore_destination(&proj, Path::new("sub/build")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn o_rust_03_task_order_report_rejects_symlink_ancestors_and_leaf_before_remove_or_read() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join("reports/rewind")).unwrap();
        fs::create_dir_all(outside.join("rewind")).unwrap();
        let outside_report_1 = outside.join("reports/rewind/task-order.txt");
        let outside_report_2 = outside.join("rewind/task-order.txt");
        let outside_leaf_victim = outside.join("victim.txt");
        fs::write(&outside_report_1, ":a\tSUCCESS\n").unwrap();
        fs::write(&outside_report_2, ":a\tSUCCESS\n").unwrap();
        fs::write(&outside_leaf_victim, "victim-keep\n").unwrap();

        // 1. Symlink at `build`
        let proj1 = dir.path().join("proj1");
        fs::create_dir_all(&proj1).unwrap();
        symlink(&outside, proj1.join("build")).unwrap();
        let err1 = clear_stale_task_order_report(&proj1).unwrap_err();
        assert!(err1.to_string().contains("symlink"), "{err1:#}");
        assert_eq!(fs::read_to_string(&outside_report_1).unwrap(), ":a\tSUCCESS\n");
        let v_err1 = verify_executed_task_order(&proj1, &s(&[":a"]), true).unwrap_err();
        assert!(v_err1.to_string().contains("symlink"), "{v_err1:#}");

        // 2. Symlink at `build/reports`
        let proj2 = dir.path().join("proj2");
        fs::create_dir_all(proj2.join("build")).unwrap();
        symlink(&outside, proj2.join("build/reports")).unwrap();
        let err2 = clear_stale_task_order_report(&proj2).unwrap_err();
        assert!(err2.to_string().contains("symlink"), "{err2:#}");
        assert_eq!(fs::read_to_string(&outside_report_2).unwrap(), ":a\tSUCCESS\n");
        let v_err2 = verify_executed_task_order(&proj2, &s(&[":a"]), true).unwrap_err();
        assert!(v_err2.to_string().contains("symlink"), "{v_err2:#}");

        // 3. Symlink at leaf `build/reports/rewind/task-order.txt`
        let proj3 = dir.path().join("proj3");
        fs::create_dir_all(proj3.join("build/reports/rewind")).unwrap();
        symlink(&outside_leaf_victim, proj3.join(TASK_ORDER_REPORT_REL)).unwrap();
        let err3 = clear_stale_task_order_report(&proj3).unwrap_err();
        assert!(err3.to_string().contains("symlink"), "{err3:#}");
        assert_eq!(fs::read_to_string(&outside_leaf_victim).unwrap(), "victim-keep\n");
        let v_err3 = verify_executed_task_order(&proj3, &s(&[":a"]), true).unwrap_err();
        assert!(v_err3.to_string().contains("symlink"), "{v_err3:#}");
    }

    #[test]
    fn o_rust_04_snapshot_bisection_requires_full_order_witness_confirmation() {
        use std::cell::RefCell;

        let proj = tempfile::tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "").unwrap();
        fs::create_dir_all(proj.path().join("build")).unwrap();

        let passing = s(&[":p1", ":gen", ":use"]);
        let failing = s(&[":p1", ":use", ":gen"]);
        let make_cfg = |max_runs: usize| BisectTasksConfig {
            project_dir: proj.path().display().to_string(),
            tasks: passing.clone(),
            passing_order: Some(passing.clone()),
            failing_order: Some(failing.clone()),
            max_runs,
            snapshot: crate::snapshot::SnapshotRunConfig {
                mode: crate::snapshot::SnapshotMode::Turbo,
                threshold_steps: Some(1),
                ..Default::default()
            },
            ..Default::default()
        };

        // 1. With ample budget, both witnesses (`[":gen", ":use"]` and `[":use", ":gen"]`)
        //    must be confirmed as complete unsplit clean invocations before `found_critical_pair`.
        let calls: RefCell<Vec<(Vec<String>, bool)>> = RefCell::new(Vec::new());
        let ok_report = run_bisect_tasks_with_eval_and_snapshots(
            proj.path(),
            &passing,
            &failing,
            &make_cfg(20),
            |tasks, clean| {
                calls.borrow_mut().push((tasks.to_vec(), clean));
                if clean {
                    let b = proj.path().join("build");
                    if b.exists() {
                        fs::remove_dir_all(&b).unwrap();
                    }
                    fs::create_dir_all(&b).unwrap();
                }
                let mut ok = true;
                for t in tasks {
                    if t == ":gen" {
                        fs::write(proj.path().join("build/gen.txt"), "ok").unwrap();
                    } else if t == ":use" && !proj.path().join("build/gen.txt").is_file() {
                        ok = false;
                        break;
                    }
                }
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "missing output".to_string()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(ok_report.status, "found_critical_pair");
        assert_eq!(ok_report.critical_pass_order, s(&[":gen", ":use"]));
        assert_eq!(ok_report.critical_fail_order, s(&[":use", ":gen"]));
        let recorded = calls.into_inner();
        assert!(
            recorded
                .iter()
                .any(|(t, clean)| *clean && t == &ok_report.critical_pass_order),
            "expected full clean confirmation of critical_pass_order {:?}: {recorded:?}",
            ok_report.critical_pass_order
        );
        assert!(
            recorded
                .iter()
                .any(|(t, clean)| *clean && t == &ok_report.critical_fail_order),
            "expected full clean confirmation of critical_fail_order {:?}: {recorded:?}",
            ok_report.critical_fail_order
        );

        // 2. When split discovery leaves zero budget for full-order confirmation (`max_runs = 3`),
        //    must return `budget_exhausted` instead of certifying `found_critical_pair`.
        let exhausted = run_bisect_tasks_with_eval_and_snapshots(
            proj.path(),
            &passing,
            &failing,
            &make_cfg(3),
            |tasks, _clean| {
                let g = tasks.iter().position(|t| t == ":gen");
                let u = tasks.iter().position(|t| t == ":use");
                let ok = !matches!((g, u), (Some(gi), Some(ui)) if gi > ui);
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "missing output".to_string()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(exhausted.status, "budget_exhausted");
        assert!(exhausted.truncated_by_budget);
        assert!(exhausted.critical_pair.is_none());
        assert_eq!(exhausted.runs_executed, 3);

        // 3. If clean full-order execution of the reduced fail witness passes (only failed in split
        //    suffix mode), must reject `found_critical_pair`.
        let unconfirmed = run_bisect_tasks_with_eval_and_snapshots(
            proj.path(),
            &passing,
            &failing,
            &make_cfg(20),
            |tasks, clean| {
                if clean {
                    let b = proj.path().join("build");
                    if b.exists() {
                        fs::remove_dir_all(&b).unwrap();
                    }
                    fs::create_dir_all(&b).unwrap();
                }
                let ok = if clean && tasks == s(&[":use", ":gen"]).as_slice() {
                    true
                } else {
                    let mut passed = true;
                    for t in tasks {
                        if t == ":gen" {
                            fs::write(proj.path().join("build/gen.txt"), "ok").unwrap();
                        } else if t == ":use" && !proj.path().join("build/gen.txt").is_file() {
                            passed = false;
                            break;
                        }
                    }
                    passed
                };
                Ok(TaskOrderEval {
                    passed: ok,
                    output_hashes: BTreeMap::new(),
                    excerpt: if ok {
                        String::new()
                    } else {
                        "split-only failure".to_string()
                    },
                })
            },
        )
        .unwrap();
        // AG-STAT-01: Turbo confirms split failures cleanly during ddmin, so `[":use", ":gen"]`
        // (which passes cleanly) is rejected as a false split-only failure rather than shrinking
        // to a bogus 2-task witness.
        assert_ne!(unconfirmed.minimal_subset, s(&[":use", ":gen"]));
        assert_eq!(unconfirmed.minimal_subset, s(&[":p1", ":gen", ":use"]));
    }

    #[test]
    fn o_rust_05_bisect_outcome_distinguishes_silent_build_failure_from_output_divergence() {
        let passing = s(&[":gen", ":use"]);
        let failing = s(&[":use", ":gen"]);

        let silent_fail = bisect_task_order_with_eval_and_outcome(&passing, &failing, 10, |order| {
            let ok = order == passing.as_slice();
            Ok(TaskOrderEval {
                passed: ok,
                output_hashes: BTreeMap::new(),
                excerpt: String::new(),
            })
        })
        .unwrap();
        assert_eq!(silent_fail.report.status, "found_critical_pair");
        assert!(silent_fail.report.failure_excerpt.is_none());
        assert_eq!(
            silent_fail.discovery_outcome,
            Some(BuildDiscoveryOutcomeKind::BuildFailure)
        );

        let div = bisect_task_order_with_eval_and_outcome(&passing, &failing, 10, |order| {
            let mut hashes = BTreeMap::new();
            hashes.insert(
                "build/app.jar".to_string(),
                if order == passing.as_slice() {
                    "sha256:aaa"
                } else {
                    "sha256:bbb"
                }
                .to_string(),
            );
            Ok(TaskOrderEval {
                passed: true,
                output_hashes: hashes,
                excerpt: String::new(),
            })
        })
        .unwrap();
        assert_eq!(div.report.status, "found_critical_pair");
        assert_eq!(
            div.discovery_outcome,
            Some(BuildDiscoveryOutcomeKind::OutputDivergence)
        );
    }

    #[cfg(unix)]
    #[test]
    fn p_rust_03_run_bisect_tasks_pins_no_configuration_cache_after_fallback_and_reestablishes_baselines() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"cc-fallback\"\n").unwrap();
        fs::write(proj.join("build.gradle.kts"), "// root\n").unwrap();

        let gradlew = proj.join("gradlew");
        let args_log = proj.join("gradlew-args.log");

        // Fake gradlew:
        // - `:prep`/`:pkg` with `--configuration-cache`: passes when `:sub-a:gen` precedes `:sub-b:use`.
        // - When `--configuration-cache` is passed and `:sub-b:use` precedes `:sub-a:gen` (e.g. failing_order),
        //   it triggers a CC incompatibility error on the CC attempt.
        // - On `--no-configuration-cache`, `:sub-b:use` before `:sub-a:gen` fails with the real task-order error,
        //   while `:sub-a:gen` before `:sub-b:use` passes.
        let script = r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> gradlew-args.log
cc=0
no_cc=0
for arg in "$@"; do
  if [ "$arg" = "--configuration-cache" ]; then cc=1; fi
  if [ "$arg" = "--no-configuration-cache" ]; then no_cc=1; fi
done

read_active_order() {
  python3 -c '
import struct
with open(".rewind/active-task-order.bin", "rb") as f:
    data = f.read()
count = struct.unpack_from("<I", data, 24)[0]
pos = 28
out = []
for _ in range(count):
    ln = struct.unpack_from("<I", data, pos)[0]
    pos += 4
    out.append(data[pos:pos+ln].decode("utf-8"))
    pos += ln
print(",".join(out))
'
}

order="$(read_active_order)"
mkdir -p build/reports/rewind
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt

if [ "$cc" -eq 1 ] && [ "$no_cc" -eq 0 ] && [[ "$order" == *":sub-b:use"*":sub-a:gen"* ]]; then
  echo "Configuration cache problems found in this build" >&2
  exit 1
fi

if [[ "$order" == *":sub-b:use"*":sub-a:gen"* ]]; then
  echo "Task :sub-b:use failed because :sub-a:gen ran later" >&2
  exit 1
fi
exit 0
"#;
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let cfg = BisectTasksConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: s(&[":prep", ":sub-a:gen", ":sub-b:use", ":pkg"]),
            passing_order: Some(s(&[":prep", ":sub-a:gen", ":sub-b:use", ":pkg"])),
            failing_order: Some(s(&[":pkg", ":sub-b:use", ":sub-a:gen", ":prep"])),
            gradle_args: vec!["--configuration-cache".to_string()],
            max_runs: 30,
            ..Default::default()
        };

        let report = run_bisect_tasks(&cfg).unwrap();
        assert_eq!(report.status, "found_critical_pair");
        let pair = report.critical_pair.unwrap();
        assert_eq!(pair.producer_before_in_pass, ":sub-a:gen");
        assert_eq!(pair.consumer_after_in_pass, ":sub-b:use");
        assert_eq!(report.critical_pass_order, s(&[":sub-a:gen", ":sub-b:use"]));
        assert_eq!(report.critical_fail_order, s(&[":sub-b:use", ":sub-a:gen"]));

        let logged = fs::read_to_string(&args_log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        // Invocation 1: passing_order with CC enabled.
        // Invocation 2: failing_order tries CC, hits CC incompatibility -> Invocation 3 retries with --no-configuration-cache.
        // Every invocation after #2 (including re-established passing_order baseline and all witnesses) MUST be pinned
        // to --no-configuration-cache and must NEVER pass --configuration-cache.
        let first_no_cc_idx = lines
            .iter()
            .position(|l| l.contains("--no-configuration-cache"))
            .expect("expected CC fallback invocation with --no-configuration-cache");
        assert!(first_no_cc_idx >= 1, "expected initial CC run(s) before fallback: {lines:?}");
        for line in &lines[first_no_cc_idx..] {
            assert!(
                line.contains("--no-configuration-cache"),
                "post-fallback invocation must pass --no-configuration-cache: {line}"
            );
            assert!(
                !line.contains("--configuration-cache"),
                "post-fallback invocation must strip --configuration-cache: {line}"
            );
        }
        // Verify passing baseline was re-established after fallback with --no-configuration-cache.
        assert!(
            lines.len() >= first_no_cc_idx + 2,
            "expected re-established baseline and subsequent runs after fallback: {lines:?}"
        );

        // Scenario 2: If failing_order only failed due to CC incompatibility and passes under
        // --no-configuration-cache, standalone bisection must report `failing_order_passed`
        // rather than bisecting a CC error against a CC-enabled passing baseline.
        let _ = fs::remove_file(&args_log);
        let cc_only_script = r#"#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> gradlew-args.log
cc=0
no_cc=0
for arg in "$@"; do
  if [ "$arg" = "--configuration-cache" ]; then cc=1; fi
  if [ "$arg" = "--no-configuration-cache" ]; then no_cc=1; fi
done
order="$(python3 -c '
import struct
with open(".rewind/active-task-order.bin", "rb") as f:
    data = f.read()
count = struct.unpack_from("<I", data, 24)[0]
pos = 28
out = []
for _ in range(count):
    ln = struct.unpack_from("<I", data, pos)[0]
    pos += 4
    out.append(data[pos:pos+ln].decode("utf-8"))
    pos += ln
print(",".join(out))
')"
mkdir -p build/reports/rewind
printf '%s\n' "$order" | tr ',' '\n' > build/reports/rewind/task-order.txt
if [ "$cc" -eq 1 ] && [ "$no_cc" -eq 0 ] && [[ "$order" == *":sub-b:use"*":sub-a:gen"* ]]; then
  echo "Configuration cache problems found in this build" >&2
  exit 1
fi
exit 0
"#;
        fs::write(&gradlew, cc_only_script).unwrap();
        let cc_only_cfg = BisectTasksConfig {
            gradle_args: Vec::new(),
            ..cfg
        };
        let cc_only_report = run_bisect_tasks(&cc_only_cfg).unwrap();
        assert_eq!(cc_only_report.status, "failing_order_passed");
    }

    #[test]
    fn p_rust_03_cc_fallback_during_prefilter_or_bisect_reestablishes_baselines_under_no_cc() {
        let passing = s(&[":prep", ":gen", ":use", ":pkg"]);
        let failing = s(&[":pkg", ":use", ":gen", ":prep"]);
        let pairs = vec![(":gen".to_string(), ":use".to_string())];

        let mut trace: Vec<(Vec<String>, Option<bool>)> = Vec::new();
        let report = bisect_task_order_with_overlap_prefilter_and_cc(
            &passing,
            &failing,
            &pairs,
            20,
            None,
            |order, cc_mode| {
                trace.push((order.to_vec(), cc_mode));
                // Baselines run fine under initial CC (`None` -> `Some(true)`),
                // but the 2-task probe `[":use", ":gen"]` triggers CC fallback -> `Some(false)`.
                let effective_cc = if cc_mode == Some(false) || order == [":use", ":gen"] {
                    false
                } else {
                    true
                };
                let g = order.iter().position(|t| t == ":gen");
                let u = order.iter().position(|t| t == ":use");
                let passed = matches!((g, u), (Some(gi), Some(ui)) if gi < ui);
                Ok((
                    TaskOrderEval {
                        passed,
                        output_hashes: BTreeMap::new(),
                        excerpt: if passed {
                            String::new()
                        } else {
                            "missing output".to_string()
                        },
                    },
                    Some(effective_cc),
                ))
            },
        )
        .unwrap();

        assert_eq!(report.status, "found_critical_pair");
        assert_eq!(report.critical_pass_order, s(&[":gen", ":use"]));
        assert_eq!(report.critical_fail_order, s(&[":use", ":gen"]));

        // Locate the fallback call `[":use", ":gen"]` with `cc_mode != Some(false)`:
        let fallback_idx = trace
            .iter()
            .position(|(o, cc)| o == &[":use", ":gen"] && *cc != Some(false))
            .expect("expected initial CC fallback trigger");
        let after = &trace[fallback_idx + 1..];
        assert!(
            after.iter().all(|(_, cc)| *cc == Some(false)),
            "all post-fallback evaluations must pin Some(false): {trace:?}"
        );
        assert!(
            after.iter().any(|(o, _)| o == &passing),
            "passing baseline must be re-established under Some(false): {after:?}"
        );
        assert!(
            after.iter().any(|(o, _)| o == &failing),
            "failing baseline must be re-established under Some(false): {after:?}"
        );
        assert!(
            after.iter().any(|(o, _)| o == &[":gen", ":use"]),
            "pass witness must be re-evaluated under Some(false): {after:?}"
        );
    }

    #[test]
    fn q_rust_03_rejects_boilerplate_only_tails_and_returns_inconclusive() {
        let ord1 = s(&[":a", ":b"]);
        let ord2 = s(&[":b", ":a"]);

        // Two distinct failures whose excerpts only retain Gradle boilerplate tails
        // (`BUILD FAILED in 3s` vs `BUILD FAILED in 8s` + Run with --stacktrace + Get more help)
        // must NEVER match as `both_orders_failed`; they must return `inconclusive`.
        let boilerplate_only = bisect_task_order_with_eval(&ord1, &ord2, 10, |order| {
            let excerpt = if order[0] == ":a" {
                "FAILURE: Build failed with an exception.\n\n* Try:\n> Run with --stacktrace option to get the stack trace.\n> Get more help at https://help.gradle.org.\n\nBUILD FAILED in 3s"
            } else {
                "FAILURE: Build failed with an exception.\n\n* Try:\n> Run with --stacktrace option to get the stack trace.\n> Run with --info or --debug option to get more log output.\n> Get more help at https://help.gradle.org.\n\nBUILD FAILED in 8s"
            };
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: excerpt.to_string(),
            })
        })
        .unwrap();
        assert_eq!(boilerplate_only.status, "inconclusive");

        // Identical boilerplate-only strings (even exact same duration) also cannot certify `both_orders_failed`.
        let identical_boilerplate = bisect_task_order_with_eval(&ord1, &ord2, 10, |_| {
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: "BUILD FAILED in 3s\n> Run with --stacktrace option to get the stack trace.\n> Get more help at https://help.gradle.org.".to_string(),
            })
        })
        .unwrap();
        assert_eq!(identical_boilerplate.status, "inconclusive");

        // Substantive failure lines followed by different boilerplate tails DO match.
        let matching_with_different_boilerplate = bisect_task_order_with_eval(&ord1, &ord2, 10, |order| {
            let excerpt = if order[0] == ":a" {
                "Execution failed for task ':compileJava'.\n> bad type\n* Try:\n> Run with --stacktrace option to get the stack trace.\nBUILD FAILED in 3s"
            } else {
                "Execution failed for task ':compileJava'.\n> bad type\n> Get more help at https://help.gradle.org.\nBUILD FAILED in 8s"
            };
            Ok(TaskOrderEval {
                passed: false,
                output_hashes: BTreeMap::new(),
                excerpt: excerpt.to_string(),
            })
        })
        .unwrap();
        assert_eq!(matching_with_different_boilerplate.status, "both_orders_failed");
    }

    #[cfg(unix)]
    #[test]
    fn s_rust_05_run_bisect_tasks_preserves_nondeterministic_output_status() {
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let proj = dir.path();
        fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        let gradlew = proj.join("gradlew");
        let counter_file = proj.join("run_counter.txt");

        let script = format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
n=0
if [ -f "{counter}" ]; then
  n=$(cat "{counter}")
fi
n=$((n + 1))
echo "$n" > "{counter}"
mkdir -p build/reports/rewind build/out
printf ':compileJava\n:jar\n' > build/reports/rewind/task-order.txt
printf 'build=%s\n' "$n" > build/out/info.properties
exit 0
"#,
            counter = counter_file.display(),
        );
        fs::write(&gradlew, script).unwrap();
        let mut perms = fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gradlew, perms).unwrap();

        let cfg = BisectTasksConfig {
            project_dir: proj.to_string_lossy().into_owned(),
            tasks: s(&[":compileJava", ":jar"]),
            passing_order: None,
            failing_order: None,
            output_files: vec!["build/out/info.properties".to_string()],
            gradle_args: vec!["--no-configuration-cache".to_string()],
            check_seeds: 3,
            base_seed: 0,
            max_runs: 10,
            ..Default::default()
        };

        let report = run_bisect_tasks(&cfg).unwrap();
        assert_eq!(report.status, "nondeterministic_output");
        assert_eq!(
            report.divergent_output_paths,
            vec!["build/out/info.properties".to_string()]
        );
        assert!(
            report.diagnosis.contains("Same task order, different bytes"),
            "{}",
            report.diagnosis
        );
    }

    #[test]
    fn t_rust_03_snapshot_bisection_requires_full_order_clean_confirmation_for_both_orders_failed() {
        use std::cell::RefCell;

        let proj = tempfile::tempdir().unwrap();
        fs::write(proj.path().join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        fs::write(proj.path().join("build.gradle.kts"), "").unwrap();
        fs::create_dir_all(proj.path().join("build")).unwrap();

        let passing = s(&[":p1", ":gen", ":use"]);
        let failing = s(&[":p1", ":use", ":gen"]);
        let make_cfg = |max_runs: usize| BisectTasksConfig {
            project_dir: proj.path().display().to_string(),
            tasks: passing.clone(),
            passing_order: Some(passing.clone()),
            failing_order: Some(failing.clone()),
            max_runs,
            snapshot: crate::snapshot::SnapshotRunConfig {
                mode: crate::snapshot::SnapshotMode::Turbo,
                threshold_steps: Some(1),
                ..Default::default()
            },
            ..Default::default()
        };

        // 1. Prefix `[":p1"]` fails for both orders, while clean full orders BOTH pass -> must NOT
        //    return `both_orders_failed`; must run full clean confirmation and return `inconclusive`.
        let calls_false_prefix: RefCell<Vec<(Vec<String>, bool)>> = RefCell::new(Vec::new());
        let false_prefix_rep = run_bisect_tasks_with_eval_and_snapshots(
            proj.path(),
            &passing,
            &failing,
            &make_cfg(10),
            |tasks, clean| {
                calls_false_prefix.borrow_mut().push((tasks.to_vec(), clean));
                let is_prefix_only = tasks.len() < 3;
                Ok(TaskOrderEval {
                    passed: !is_prefix_only,
                    output_hashes: BTreeMap::new(),
                    excerpt: if is_prefix_only {
                        "Execution failed for task ':p1': prefix-only missing downstream tasks"
                            .to_string()
                    } else {
                        String::new()
                    },
                })
            },
        )
        .unwrap();
        // AG-STAT-01: Turbo confirms prefix-only failures cleanly against the full order, so both
        // clean full orders pass and bisection accurately reports `failing_order_passed` instead of
        // `both_orders_failed`.
        assert_eq!(false_prefix_rep.status, "failing_order_passed");
        assert!(!false_prefix_rep.truncated_by_budget);
        assert!(false_prefix_rep.runs_executed >= 3);
        assert!(
            calls_false_prefix
                .borrow()
                .iter()
                .any(|(t, clean)| *clean && t == &passing),
            "must execute full clean confirmation for passing baseline: {:?}",
            calls_false_prefix.borrow()
        );

        // 2. Genuine failure in both complete orders (and prefix), with insufficient budget for
        //    confirming both baselines cleanly (`max_runs = 1`; with AG-STAT-01 `min_split_budget = 3`,
        //    `max_runs = 2` runs both full clean baselines directly) -> charges budget
        //    and returns `inconclusive` with `truncated_by_budget = true`.
        for tight_budget in [1usize] {
            let calls_tight: RefCell<Vec<(Vec<String>, bool)>> = RefCell::new(Vec::new());
            let tight_rep = run_bisect_tasks_with_eval_and_snapshots(
                proj.path(),
                &passing,
                &failing,
                &make_cfg(tight_budget),
                |tasks, clean| {
                    calls_tight.borrow_mut().push((tasks.to_vec(), clean));
                    Ok(TaskOrderEval {
                        passed: false,
                        output_hashes: BTreeMap::new(),
                        excerpt: "Execution failed for task ':p1': deterministic compile error"
                            .to_string(),
                    })
                },
            )
            .unwrap();
            assert_eq!(
                tight_rep.status, "budget_exhausted",
                "budget={tight_budget} must not certify both_orders_failed without confirming both full orders"
            );
            assert!(tight_rep.truncated_by_budget);
            assert_eq!(tight_rep.runs_executed, tight_budget);
            assert_eq!(calls_tight.borrow().len(), tight_budget);
        }

        // 3. With ample budget (`max_runs = 10`) and genuine matching failure on BOTH clean full
        //    orders -> confirms both baselines cleanly and returns `both_orders_failed`.
        let calls_confirmed: RefCell<Vec<(Vec<String>, bool)>> = RefCell::new(Vec::new());
        let confirmed_rep = run_bisect_tasks_with_eval_and_snapshots(
            proj.path(),
            &passing,
            &failing,
            &make_cfg(10),
            |tasks, clean| {
                calls_confirmed.borrow_mut().push((tasks.to_vec(), clean));
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: if tasks.len() < 3 {
                        "Execution failed for task ':p1': prefix error".to_string()
                    } else {
                        "Execution failed for task ':compileJava': real full failure".to_string()
                    },
                })
            },
        )
        .unwrap();
        assert_eq!(confirmed_rep.status, "both_orders_failed");
        assert!(!confirmed_rep.truncated_by_budget);
        assert_eq!(confirmed_rep.runs_executed, 4);
        assert_eq!(
            confirmed_rep.failure_excerpt.as_deref(),
            Some("Execution failed for task ':compileJava': real full failure")
        );
        let recorded = calls_confirmed.into_inner();
        assert!(
            recorded
                .iter()
                .any(|(t, clean)| *clean && t == &passing),
            "must execute full clean confirmation for passing baseline: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .any(|(t, clean)| *clean && t == &failing),
            "must execute full clean confirmation for failing baseline: {recorded:?}"
        );

        // 4. Prefix failed identically, but full clean orders fail with DIFFERENT errors ->
        //    must downgrade to `different_failures`.
        let diff_rep = run_bisect_tasks_with_eval_and_snapshots(
            proj.path(),
            &passing,
            &failing,
            &make_cfg(10),
            |tasks, _clean| {
                let excerpt = if tasks.len() < 3 {
                    "Execution failed for task ':p1': same prefix failure"
                } else if tasks == passing.as_slice() {
                    "Execution failed for task ':gen': error A"
                } else {
                    "Execution failed for task ':use': error B"
                };
                Ok(TaskOrderEval {
                    passed: false,
                    output_hashes: BTreeMap::new(),
                    excerpt: excerpt.to_string(),
                })
            },
        )
        .unwrap();
        assert_eq!(diff_rep.status, "different_failures");
        assert_eq!(diff_rep.runs_executed, 4);
    }

    #[cfg(unix)]
    #[test]
    fn ah_rust_10_signal_terminated_gradle_is_excluded_from_bisect_and_yields_inconclusive() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::verify_cache::TempDirGuard::new("bisect-tasks-signal-term").unwrap();
        let proj = dir.path();
        fs::write(proj.join("settings.gradle"), "rootProject.name = 'demo'\n").unwrap();
        fs::write(proj.join("build.gradle"), "plugins { id 'base' }\n").unwrap();
        let gradlew = proj.join("gradlew");
        // Emits failing-looking stderr AND dies by SIGKILL (`kill -9 $$`) without writing task-order.txt.
        fs::write(
            &gradlew,
            "#!/bin/sh\necho \"FAILURE: Build failed with an exception.\" >&2\nkill -9 $$\n",
        )
        .unwrap();
        fs::set_permissions(&gradlew, fs::Permissions::from_mode(0o755)).unwrap();

        let err = execute_gradle_with_task_control_roots(
            proj,
            &gradlew,
            &s(&[":gen", ":use"]),
            &[],
            &[],
            Some(&s(&[":gen", ":use"])),
            None,
            None,
            TaskControlOptions::default(),
            &InitScriptLookupRoots::default(),
        )
        .unwrap_err();
        let sig_err = err
            .downcast_ref::<GradleSignalTerminated>()
            .expect("must detect signal termination before OrderNotVerified / TaskOrderEval");
        assert_eq!(sig_err.signal, Some(9));

        let snap_cfg = BisectTasksConfig {
            project_dir: proj.display().to_string(),
            tasks: s(&[":gen", ":use"]),
            passing_order: Some(s(&[":gen", ":use"])),
            failing_order: Some(s(&[":use", ":gen"])),
            ..Default::default()
        };
        let err_snap = execute_gradle_task_order_with_snapshot_control(
            proj,
            &gradlew,
            &snap_cfg,
            &s(&[":gen", ":use"]),
            false,
        )
        .unwrap_err();
        assert_eq!(
            err_snap
                .downcast_ref::<GradleSignalTerminated>()
                .expect("snapshot control must detect signal termination")
                .signal,
            Some(9)
        );

        let report = run_bisect_tasks(&snap_cfg).unwrap();
        assert_eq!(report.status, "inconclusive");
        assert!(report.failure_excerpt.is_none(), "{report:?}");
        assert!(report.critical_pair.is_none(), "{report:?}");
        assert!(
            report.diagnosis.contains("terminated by signal 9"),
            "{report:?}"
        );
    }
}
