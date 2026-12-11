use crate::build_snapshot::{
    build_gradle_snapshot_args, evaluate_task_order_with_snapshot_cache,
    BuildPrefixSnapshotCache, BuildSnapshotStats, AcceleratedEvalRequest,
};
use crate::gradle::{
    apply_snapshot_command_spec, build_error_excerpt, hash_output_files,
    resolve_jdk_env_for_snapshot, resolve_gradlew, run_gradle_check_build, GradleCheckBuildParams,
};
use crate::jdk_toolchain::default_toolchains_root;
use crate::snapshot::{backend_for_mode, SnapshotCommandSpec, SnapshotMode, SnapshotRunConfig};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::process::Command;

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
    F: FnMut(&[String]) -> Result<TaskOrderEval>,
{
    fn new(eval: F, max_runs: usize) -> Self {
        Self {
            eval,
            max_runs,
            runs_executed: 0,
            cache_hits: 0,
            cache: HashMap::new(),
        }
    }

    fn run(&mut self, order: &[String]) -> Result<Option<TaskOrderEval>> {
        let key = order.to_vec();
        if let Some(cached) = self.cache.get(&key) {
            self.cache_hits += 1;
            return Ok(Some(cached.clone()));
        }
        if self.runs_executed >= self.max_runs {
            return Ok(None);
        }
        self.runs_executed += 1;
        let outcome = (self.eval)(order)?;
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

/// Build an adjacent-swap interpolation sequence transforming `start` into `target`.
///
/// Returns `(states, swaps)` where `states.len() == swaps.len() + 1`, `states[0] == start`,
/// `states[m] == target`, and `swaps[k] = (a, b)` means `states[k]` has `a` immediately before
/// `b` and `states[k + 1]` swaps them so `b` precedes `a`.
fn build_inversion_interpolation(
    start: &[String],
    target: &[String],
) -> (Vec<Vec<String>>, Vec<(String, String)>) {
    let mut current = start.to_vec();
    let mut states = vec![current.clone()];
    let mut swaps = Vec::new();

    for (i, wanted) in target.iter().enumerate() {
        let mut j = i;
        while j < current.len() && &current[j] != wanted {
            j += 1;
        }
        if j >= current.len() {
            continue;
        }
        while j > i {
            let left = current[j - 1].clone();
            let right = current[j].clone();
            current.swap(j - 1, j);
            swaps.push((left, right));
            states.push(current.clone());
            j -= 1;
        }
    }

    (states, swaps)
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
    if passing_order.is_empty() || failing_order.is_empty() {
        bail!("both passing_order and failing_order must be non-empty");
    }
    if max_runs == 0 {
        bail!("max_runs must be >= 1");
    }

    let (norm_pass, norm_fail) = normalize_order_pair(passing_order, failing_order);
    let (states, swaps) = build_inversion_interpolation(&norm_pass, &norm_fail);
    let m = swaps.len();

    let mut runner = CachedEvaluator::new(eval, max_runs);

    let Some(base_eval) = runner.run(&states[0])? else {
        return Ok(BisectTasksReport {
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
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: "Evaluation budget exhausted before baseline passing order could run."
                .to_string(),
            snapshot_stats: None,
        });
    };

    if !base_eval.passed {
        return Ok(BisectTasksReport {
            status: "passing_order_failed".to_string(),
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
            failure_excerpt: non_empty_string(&base_eval.excerpt),
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: "Supposed passing_order failed; cannot bisect a pass-to-fail transition."
                .to_string(),
            snapshot_stats: None,
        });
    }

    if m == 0 {
        return Ok(BisectTasksReport {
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
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: "Passing and failing task orders have zero inversions.".to_string(),
            snapshot_stats: None,
        });
    }

    let Some(end_eval) = runner.run(&states[m])? else {
        return Ok(BisectTasksReport {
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
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: "Evaluation budget exhausted before failing order could run.".to_string(),
            snapshot_stats: None,
        });
    };

    if is_equivalent_pass(&end_eval, &base_eval) {
        return Ok(BisectTasksReport {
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
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: "Supposed failing_order passed with identical outputs; no conflict reproduced."
                .to_string(),
            snapshot_stats: None,
        });
    }

    let mut last_failure_excerpt = non_empty_string(&end_eval.excerpt);

    // Binary search over [0..m] to find exact transition (states[lo] passes, states[lo+1] fails).
    let mut lo = 0usize;
    let mut hi = m;
    let mut truncated_by_budget = false;

    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        match runner.run(&states[mid])? {
            None => {
                truncated_by_budget = true;
                break;
            }
            Some(mid_eval) => {
                if is_equivalent_pass(&mid_eval, &base_eval) {
                    lo = mid;
                } else {
                    if let Some(ex) = non_empty_string(&mid_eval.excerpt) {
                        last_failure_excerpt = Some(ex);
                    }
                    hi = mid;
                }
            }
        }
    }

    if truncated_by_budget && lo + 1 < hi {
        return Ok(BisectTasksReport {
            status: "budget_exhausted".to_string(),
            passing_order: norm_pass,
            failing_order: norm_fail,
            interpolation_steps: m,
            transition_index: None,
            minimal_subset: states[hi].clone(),
            critical_pass_order: Vec::new(),
            critical_fail_order: Vec::new(),
            critical_pair: None,
            runs_executed: runner.runs_executed,
            cache_hits: runner.cache_hits,
            truncated_by_budget: true,
            failure_excerpt: last_failure_excerpt,
            lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
            diagnosis: format!(
                "Evaluation budget ({max_runs}) exhausted during binary search at window [{lo}..{hi}]."
            ),
            snapshot_stats: None,
        });
    }

    let (producer, consumer) = swaps[lo].clone();
    let pass_k = &states[lo];
    let fail_k1 = &states[lo + 1];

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
        let sub_pass = filter_order(pass_k, &keep);
        let sub_fail = filter_order(fail_k1, &keep);

        let Some(p_eval) = runner.run(&sub_pass)? else {
            return Ok(SubsetCheck::BudgetExhausted);
        };
        if !p_eval.passed {
            return Ok(SubsetCheck::No);
        }
        let Some(f_eval) = runner.run(&sub_fail)? else {
            return Ok(SubsetCheck::BudgetExhausted);
        };
        let diverges = !f_eval.passed
            || (!p_eval.output_hashes.is_empty() && f_eval.output_hashes != p_eval.output_hashes);
        if diverges {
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
    let minimal_subset = filter_order(pass_k, &keep_final);

    let critical_pair = build_critical_pair(producer.clone(), consumer.clone());
    let diagnosis = format!(
        "Critical task-order pair found at inversion step {lo}/{m}: `{producer}` must run before `{consumer}` (reduced from {} tasks to {} minimal tasks). Fix: {}",
        norm_pass.len(),
        minimal_subset.len(),
        critical_pair.kotlin_fix
    );

    Ok(BisectTasksReport {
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
        lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
        diagnosis,
        snapshot_stats: None,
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

/// Format the `-Prewind.swapTaskPair=TaskA,TaskB` Gradle property argument.
pub fn swap_task_pair(task_a: &str, task_b: &str) -> String {
    format!("-Prewind.swapTaskPair={task_a},{task_b}")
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
    let mut cmd = Command::new(gradlew);
    cmd.current_dir(project_dir);
    if let Some(order) = explicit_order.filter(|o| !o.is_empty()) {
        cmd.args(order);
        cmd.arg(format!("-Prewind.taskOrder={}", order.join(",")));
    } else {
        cmd.args(tasks);
    }
    if let Some(seed) = task_order_seed {
        cmd.arg(format!("-Prewind.taskOrderSeed={seed}"));
    }
    if let Some((a, b)) = swap_pair {
        cmd.arg(swap_task_pair(a, b));
    }
    cmd.arg("--rerun-tasks");
    cmd.arg("--no-build-cache");
    cmd.arg("--no-daemon");
    cmd.arg("--max-workers=2");
    cmd.args(gradle_args);

    let output = cmd.output().with_context(|| {
        format!(
            "failed to execute {} in {}",
            gradlew.display(),
            project_dir.display()
        )
    })?;

    let passed = output.status.success();
    let output_hashes = hash_output_files(project_dir, output_files)?;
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

/// Execute Gradle for either a clean prefix/full task sequence (`reset_clean_before_run == true`)
/// or a CoW-restored suffix-only run (`reset_clean_before_run == false`, omitting `--rerun-tasks`).
pub fn execute_gradle_task_order_with_snapshot_control(
    project_dir: &Path,
    gradlew: &Path,
    cfg: &BisectTasksConfig,
    tasks_to_run: &[String],
    reset_clean_before_run: bool,
) -> Result<TaskOrderEval> {
    if reset_clean_before_run {
        let build_dir = project_dir.join("build");
        if build_dir.exists() {
            fs::remove_dir_all(&build_dir).with_context(|| {
                format!("failed to clean build dir '{}'", build_dir.display())
            })?;
        }
    }

    let mut args = tasks_to_run.to_vec();
    if !tasks_to_run.is_empty() {
        args.push(format!("-Prewind.taskOrder={}", tasks_to_run.join(",")));
    }
    if reset_clean_before_run {
        args.push("--rerun-tasks".to_string());
    }
    args.push("--no-daemon".to_string());
    args.push("--max-workers=2".to_string());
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

    let toolchains_root = default_toolchains_root();
    let vm_bridges_linux_jdk =
        cfg!(target_os = "macos") && cfg.snapshot.mode == SnapshotMode::Criu;
    let jdk_env = if !vm_bridges_linux_jdk {
        resolve_jdk_env_for_snapshot(&cfg.snapshot, &toolchains_root)?
    } else {
        Vec::new()
    };

    let mut cmd_spec = SnapshotCommandSpec {
        program: gradlew.display().to_string(),
        args,
        env: jdk_env,
        cwd: Some(project_dir.to_path_buf()),
    };
    if matches!(cfg.snapshot.mode, SnapshotMode::Criu | SnapshotMode::Vm) {
        let backend = backend_for_mode(cfg.snapshot.mode);
        cmd_spec = backend.prepare_command(&cmd_spec, project_dir, &cfg.snapshot, &toolchains_root)?;
    }

    let mut cmd = Command::new(&cmd_spec.program);
    apply_snapshot_command_spec(&mut cmd, &cmd_spec);
    let output = cmd.output().with_context(|| {
        format!(
            "failed to execute {} in {}",
            gradlew.display(),
            project_dir.display()
        )
    })?;

    let passed = output.status.success();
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
    let mut stats = BuildSnapshotStats::default();
    let mut report = bisect_task_order_with_eval(
        passing_order,
        failing_order,
        cfg.max_runs.max(1),
        |order| {
            let req = AcceleratedEvalRequest {
                project_dir,
                tasks: &cfg.tasks,
                gradle_args: &cfg.gradle_args,
                output_files: &cfg.output_files,
                order,
                snapshot: &cfg.snapshot,
            };
            evaluate_task_order_with_snapshot_cache(
                cache,
                &mut stats,
                &req,
                |tasks_to_run, reset_clean_before_run| eval(tasks_to_run, reset_clean_before_run),
            )
        },
    )?;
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
    let gradlew = resolve_gradlew(&project_dir)?;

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
                    return Ok(BisectTasksReport {
                        status: "no_conflict".to_string(),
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
                        failure_excerpt: None,
                        lazy_config_note: LAZY_CONFIG_NOTE.to_string(),
                        diagnosis: check_report.diagnosis,
                        snapshot_stats: None,
                    });
                }
            }
        }
    };

    let mut report = if cfg.snapshot.mode == SnapshotMode::None {
        bisect_task_order_with_eval(
            &passing_order,
            &failing_order,
            cfg.max_runs.max(1),
            |order| execute_gradle_task_order(&project_dir, &gradlew, cfg, order),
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
            gradle_args: Vec::new(),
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
        assert!(logged.contains("--no-daemon"));
        assert!(logged.contains("--max-workers=2"));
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
}
