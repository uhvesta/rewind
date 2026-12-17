//! End-to-end capsule reproduction pipeline (`E5`): environment validation,
//! deterministic/order/schedule triage, causal proof mapping, and culprit range extraction.

use crate::capsule::{
    compare_capsule_env_with_local, CapsuleTestLaunch, CapsuleTestRun, CapsuleV1, LocalEnvSnapshot,
    SyncSketchV1,
};
use crate::log_signatures::{
    classify_failure_signatures, is_environment_failure_signature, LogSignatureMatch,
    SignatureCategory,
};
use crate::prove::{CausalProof, FactorIntervention, ProofVerdict};
use crate::schema::{CanonicalEvent, EventKind, ExpectedSignature, OutcomeBreakdown, RunRecord};
use crate::store::RunStore;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Root-cause category for a proven flaky failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlakeKind {
    Schedule,
    Order,
    Environment,
    Time,
}

/// Final verdict of the 6-stage `rewind repro` pipeline.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum ReproVerdict {
    DeterministicFailure,
    FlakeProven {
        kind: FlakeKind,
    },
    FlakeSuspected {
        reason: String,
    },
    Infrastructure {
        signature_ids: Vec<String>,
        summary: String,
    },
    Inconclusive {
        reason: String,
    },
}

/// Source range implicated either by a counterfactual causal proof or by heuristic ranking.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CulpritRange {
    pub file: String,
    pub start_line: u32,
    pub end_line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u64>,
    pub proven: bool,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<usize>,
    pub detail: String,
}

/// Execution record for a single stage in the `repro` pipeline.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReproStageRecord {
    pub stage: u8,
    pub name: String,
    pub status: String,
    pub detail: String,
}

/// Configuration for `execute_repro`.
#[derive(Clone, Debug)]
pub struct ReproConfig {
    /// Number of instrumented schedule exploration seeds (default 200 when 0).
    pub seeds: u64,
    pub jobs: Option<usize>,
    /// Number of uninstrumented reruns in Stage 2 (default 3 when 0).
    pub deterministic_reruns: usize,
    /// Number of test-order perturbation probes in Stage 3 (default 3 when 0).
    pub order_seeds: u64,
    pub store_dir: PathBuf,
    pub project_dir: PathBuf,
    pub capsule_path: PathBuf,
    pub expected_signature: Option<ExpectedSignature>,
}

impl Default for ReproConfig {
    fn default() -> Self {
        Self {
            seeds: 200,
            jobs: None,
            deterministic_reruns: 3,
            order_seeds: 3,
            store_dir: PathBuf::from(".rewind/runs"),
            project_dir: PathBuf::from("."),
            capsule_path: PathBuf::from("build/reports/rewind/capsule-v1.json"),
            expected_signature: None,
        }
    }
}

/// Reconstructed JVM test launch plan derived from `CapsuleV1`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReproLaunchPlan {
    pub task_path: String,
    pub target: String,
    #[serde(default)]
    pub failing_class: Option<String>,
    #[serde(default)]
    pub failing_method: Option<String>,
    #[serde(default)]
    pub failing_fork: Option<String>,
    #[serde(default)]
    pub test_order: Vec<String>,
    #[serde(default)]
    pub jdk_version: Option<String>,
    #[serde(default)]
    pub jdk_home: Option<String>,
    #[serde(default)]
    pub executable: Option<String>,
    #[serde(default)]
    pub jvm_args: Vec<String>,
    #[serde(default)]
    pub classpath: Vec<String>,
    #[serde(default)]
    pub system_properties: BTreeMap<String, String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub max_parallel_forks: Option<u32>,
    #[serde(default)]
    pub fork_every: Option<u64>,
    #[serde(default)]
    pub redacted_args_filtered: usize,
    #[serde(default)]
    pub redacted_props_filtered: usize,
    pub capsule_path: PathBuf,
}

/// One failed test observed in an uninstrumented rerun.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UninstrumentedTestFailure {
    /// `Class#method` of the failed test; empty when the runner did not attribute the failure.
    #[serde(default)]
    pub test_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Leading stack frames of the failure, when the runner recorded them.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stack_excerpt: String,
}

/// Outcome of a single uninstrumented test rerun (Stage 2).
///
/// `passed` is the raw process exit status. The structured fields say what was actually
/// observed; `runner_started == None` means the executor reported no structured evidence, and
/// such a rerun never counts as a test failure.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UninstrumentedRunResult {
    pub passed: bool,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub duration_ms: u64,
    /// Test order actually launched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
    /// Whether the test runner started a session (`None`: no structured evidence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_started: Option<bool>,
    /// Number of distinct tests observed to finish (pass or fail).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_executed: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passed_tests: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_tests: Vec<UninstrumentedTestFailure>,
    /// Why no test was entered (missing class, bad JVM option, classpath problem, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_error: Option<String>,
    /// The rerun exceeded its wall-clock deadline and its process group was killed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub timed_out: bool,
}

/// Victim-specific outcome of one uninstrumented launch.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VictimOutcome {
    /// The victim ran and passed.
    Passed,
    /// The victim ran and failed with the capsule's failure (signature match, or any failure of
    /// the victim when no signature is available).
    FailedMatching,
    /// The victim ran and failed with a different failure.
    FailedUnmatched,
    /// The runner started but the victim was not observed to run (another test may have failed).
    NotEntered,
    /// No test was entered (launch error).
    LaunchError,
    /// The launch hit its wall-clock deadline.
    TimedOut,
    /// The executor reported no structured evidence.
    Unknown,
}

impl VictimOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            VictimOutcome::Passed => "passed",
            VictimOutcome::FailedMatching => "failed_matching",
            VictimOutcome::FailedUnmatched => "failed_unmatched",
            VictimOutcome::NotEntered => "not_entered",
            VictimOutcome::LaunchError => "launch_error",
            VictimOutcome::TimedOut => "timed_out",
            VictimOutcome::Unknown => "unknown",
        }
    }

    fn victim_entered(&self) -> bool {
        matches!(
            self,
            VictimOutcome::Passed | VictimOutcome::FailedMatching | VictimOutcome::FailedUnmatched
        )
    }
}

/// One measured launch of the order probe (Stage 3).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderProbeRun {
    pub order: Vec<String>,
    /// Probe-local id (`order-<n>`, `uninstrumented-<n>` for Stage 2 reruns of the recorded order).
    pub run_id: String,
    /// `recorded`, `shuffled`, `isolated`, `pair`, or `complement`.
    pub purpose: String,
    pub victim_outcome: VictimOutcome,
    pub victim_entered: bool,
}

/// Outcome of test-order isolation / shuffle probing (Stage 3).
///
/// Counts are measured victim outcomes: `shuffled_failures` / `shuffled_passes` count the
/// victim's matching failures / passes in the failing non-isolated order. `polluter` is only set
/// after confirmation (`[P, V]` fails with the matching victim failure, `[V]` passes, and the other
/// predecessors without `P` pass); otherwise it is `None`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderProbeResult {
    pub order_dependent: bool,
    #[serde(default)]
    pub isolated_passed: Option<bool>,
    #[serde(default)]
    pub shuffled_failures: usize,
    #[serde(default)]
    pub shuffled_passes: usize,
    #[serde(default)]
    pub polluter: Option<String>,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub isolated_passes: usize,
    #[serde(default)]
    pub isolated_failures: usize,
    /// Order in which the victim failed with the matching failure (empty if none was found).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing_order: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<OrderProbeRun>,
}

/// Summary of sketch-guided schedule exploration (Stage 3).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuidedCheckOutcome {
    pub total_schedules: usize,
    pub passed: usize,
    pub failed: usize,
    #[serde(default)]
    pub failing_run_ids: Vec<String>,
    #[serde(default)]
    pub outcome_breakdown: OutcomeBreakdown,
    /// Failing runs whose failure does not match the capsule's expected signature (filled by the
    /// pipeline): separate findings, never proved as the capsule's flake.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incidental_failing_run_ids: Vec<String>,
}

/// Schema version identifier for `ReproReport` (`rewind-repro/v1`).
pub const REPRO_SCHEMA_VERSION: &str = "rewind-repro/v1";

fn default_repro_schema_version() -> String {
    REPRO_SCHEMA_VERSION.to_string()
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Full report emitted by `execute_repro`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReproReport {
    #[serde(default = "default_repro_schema_version")]
    pub schema_version: String,
    pub verdict: ReproVerdict,
    pub target: String,
    pub capsule_path: PathBuf,
    #[serde(default)]
    pub env_mismatches: Vec<String>,
    #[serde(default)]
    pub signatures: Vec<LogSignatureMatch>,
    #[serde(default)]
    pub launch_plan: Option<ReproLaunchPlan>,
    #[serde(default)]
    pub stages: Vec<ReproStageRecord>,
    #[serde(default)]
    pub uninstrumented_runs: Vec<UninstrumentedRunResult>,
    #[serde(default)]
    pub order_probe: Option<OrderProbeResult>,
    #[serde(default)]
    pub guided_outcome: Option<GuidedCheckOutcome>,
    #[serde(default)]
    pub proof: Option<CausalProof>,
    #[serde(default)]
    pub failing_run_id: Option<String>,
    #[serde(default)]
    pub culprit_ranges: Vec<CulpritRange>,
    #[serde(default)]
    pub next_commands: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_signature: Option<ExpectedSignature>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub signature_matched_runs: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub unmatched_failures: usize,
}

/// Runtime adapter boundary invoked by `execute_repro` for live or mocked execution.
///
/// `run_uninstrumented` launches `plan.test_order` (or `plan.target` when empty) without
/// instrumentation; Stage 3 order probes call it with modified orders, so it must honour the
/// order and report structured evidence (see [`UninstrumentedRunResult`]).
pub trait ReproExecutor {
    fn run_uninstrumented(&self, plan: &ReproLaunchPlan) -> Result<UninstrumentedRunResult>;
    fn run_guided_check(
        &self,
        plan: &ReproLaunchPlan,
        sketch: Option<&SyncSketchV1>,
        seeds: u64,
        jobs: Option<usize>,
    ) -> Result<GuidedCheckOutcome>;
    fn run_prove(&self, plan: &ReproLaunchPlan, failing_run_id: &str) -> Result<CausalProof>;
    fn load_run_events(&self, run_id: &str) -> Vec<CanonicalEvent>;
    fn load_run_record(&self, _run_id: &str) -> Option<RunRecord> {
        None
    }
}

fn is_failure_outcome(outcome: &str) -> bool {
    let trimmed = outcome.trim();
    trimmed.eq_ignore_ascii_case("FAILURE")
        || trimmed.eq_ignore_ascii_case("FAILED")
        || trimmed.eq_ignore_ascii_case("FAIL")
}

fn is_synthetic_suite_method(method: &str) -> bool {
    matches!(
        method.trim(),
        "initializationError" | "classMethod" | "executionError"
    )
}

fn format_test_id(class_name: Option<&str>, method_name: &str) -> String {
    match class_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(cls) if !method_name.trim().is_empty() => format!("{cls}#{}", method_name.trim()),
        Some(cls) => cls.to_string(),
        None => method_name.trim().to_string(),
    }
}

fn is_redacted_jvm_arg(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix("-D") else {
        return false;
    };
    let Some((_, val)) = rest.split_once('=') else {
        return false;
    };
    val.trim().starts_with("sha256:")
}

fn select_launch_for_task<'a>(
    capsule: &'a CapsuleV1,
    task_path: &str,
) -> Option<&'a CapsuleTestLaunch> {
    capsule
        .test_launches
        .iter()
        .find(|l| l.task_path == task_path)
}

/// Reconstruct the exact JVM test launch plan from `capsule.test_launches` and `capsule.test_runs`.
///
/// Preserves the recorded test execution order up to and including the failing test on the
/// failing fork, and strips redacted `sha256:` `-D` JVM arguments and system properties.
pub fn build_launch_plan(capsule: &CapsuleV1, capsule_path: &Path) -> Result<ReproLaunchPlan> {
    match build_launch_plan_inner(capsule, capsule_path) {
        Ok(plan) => Ok(plan),
        Err(reason) => bail!("{reason}"),
    }
}

fn build_launch_plan_inner(
    capsule: &CapsuleV1,
    capsule_path: &Path,
) -> std::result::Result<ReproLaunchPlan, String> {
    if capsule.test_launches.is_empty() {
        return Err(format!(
            "capsule '{}' has no testLaunches to reconstruct a test command",
            capsule_path.display()
        ));
    }

    let mut ordered_runs: Vec<&CapsuleTestRun> = capsule.test_runs.iter().collect();
    ordered_runs.sort_by_key(|r| r.order);

    let failing_run = ordered_runs
        .iter()
        .copied()
        .find(|r| is_failure_outcome(&r.outcome));

    let fallback_failure = capsule.failures.iter().find(|f| {
        f.kind == "test_failure"
            || f.kind == "test_suite_failure"
            || f.class_name.is_some()
            || f.method_name.is_some()
    });

    let known_failing_task = failing_run
        .map(|r| r.task_path.as_str())
        .or_else(|| fallback_failure.map(|f| f.task_path.as_str()))
        .or_else(|| {
            capsule
                .failures
                .iter()
                .find(|f| !f.task_path.trim().is_empty())
                .map(|f| f.task_path.as_str())
        })
        .or_else(|| {
            capsule
                .tasks
                .iter()
                .find(|t| is_failure_outcome(&t.outcome) && !t.task_path.trim().is_empty())
                .map(|t| t.task_path.as_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (task_path, launch) = match known_failing_task {
        Some(failing_task) => {
            let launch = select_launch_for_task(capsule, failing_task).ok_or_else(|| {
                let available: Vec<&str> = capsule
                    .test_launches
                    .iter()
                    .map(|l| l.task_path.as_str())
                    .collect();
                format!(
                    "capsule '{}' has no testLaunch matching failing task '{}' (available: [{}])",
                    capsule_path.display(),
                    failing_task,
                    available.join(", ")
                )
            })?;
            (failing_task.to_string(), launch)
        }
        None => {
            let launch = capsule.test_launches.first().ok_or_else(|| {
                format!(
                    "capsule '{}' has no testLaunches to reconstruct a test command",
                    capsule_path.display()
                )
            })?;
            let tp = if launch.task_path.trim().is_empty() {
                ":test".to_string()
            } else {
                launch.task_path.clone()
            };
            (tp, launch)
        }
    };

    let failing_class = failing_run
        .and_then(|r| r.class_name.clone())
        .or_else(|| fallback_failure.and_then(|f| f.class_name.clone()));
    let failing_method = failing_run
        .map(|r| r.method_name.clone())
        .or_else(|| fallback_failure.and_then(|f| f.method_name.clone()));
    let failing_fork = failing_run
        .and_then(|r| r.fork.clone())
        .or_else(|| fallback_failure.and_then(|f| f.fork.clone()));

    let mut test_order: Vec<String> = Vec::new();
    let max_order = failing_run.map(|r| r.order).unwrap_or(u64::MAX);
    for r in &ordered_runs {
        if r.task_path != task_path || r.order > max_order {
            continue;
        }
        if let Some(ref f) = failing_fork {
            if r.fork.as_deref() != Some(f.as_str()) {
                continue;
            }
        }
        let id = format_test_id(r.class_name.as_deref(), &r.method_name);
        if !id.is_empty() {
            test_order.push(id);
        }
    }

    let target = match (&failing_class, &failing_method) {
        (Some(cls), Some(m)) if is_synthetic_suite_method(m) => cls.clone(),
        (Some(cls), Some(m)) if !m.trim().is_empty() => format!("{cls}#{}", m.trim()),
        (Some(cls), _) => cls.clone(),
        (None, Some(m)) if !m.trim().is_empty() => m.trim().to_string(),
        _ => task_path.clone(),
    };
    if test_order.is_empty() && target != task_path {
        test_order.push(target.clone());
    }

    let mut jvm_args = Vec::with_capacity(launch.jvm_args.len());
    let mut redacted_args_filtered = 0usize;
    for arg in &launch.jvm_args {
        if is_redacted_jvm_arg(arg) {
            redacted_args_filtered += 1;
        } else {
            jvm_args.push(arg.clone());
        }
    }

    let mut system_properties = BTreeMap::new();
    let mut redacted_props_filtered = 0usize;
    for (k, v) in &launch.system_properties {
        if v.trim().starts_with("sha256:") {
            redacted_props_filtered += 1;
        } else {
            system_properties.insert(k.clone(), v.clone());
        }
    }

    let classpath = launch
        .classpath
        .iter()
        .map(|entry| entry.path.clone())
        .collect();

    Ok(ReproLaunchPlan {
        task_path,
        target,
        failing_class,
        failing_method,
        failing_fork,
        test_order,
        jdk_version: launch.jdk_version.clone(),
        jdk_home: launch.jdk_home.clone(),
        executable: launch.executable.clone(),
        jvm_args,
        classpath,
        system_properties,
        working_dir: launch.working_dir.clone(),
        max_parallel_forks: launch.max_parallel_forks,
        fork_every: launch.fork_every,
        redacted_args_filtered,
        redacted_props_filtered,
        capsule_path: capsule_path.to_path_buf(),
    })
}

fn collect_capsule_failure_texts(capsule: &CapsuleV1) -> Vec<(String, String)> {
    let mut sources: Vec<(String, String)> = Vec::new();

    for task in &capsule.tasks {
        let mut parts = Vec::new();
        if let Some(ref s) = task.failure_summary {
            if !s.trim().is_empty() {
                parts.push(s.clone());
            }
        }
        for ex in &task.exception_chain {
            if let Some(ref t) = ex.r#type {
                parts.push(format!("{}: {}", t, ex.message.as_deref().unwrap_or("")));
            } else if let Some(ref m) = ex.message {
                parts.push(m.clone());
            }
        }
        if !parts.is_empty() {
            sources.push((format!("task:{}", task.task_path), parts.join("\n")));
        }
    }

    for f in &capsule.failures {
        let mut parts = Vec::new();
        if let Some(ref s) = f.summary {
            if !s.trim().is_empty() {
                parts.push(s.clone());
            }
        }
        for ex in &f.exception_chain {
            if let Some(ref t) = ex.r#type {
                parts.push(format!("{}: {}", t, ex.message.as_deref().unwrap_or("")));
            } else if let Some(ref m) = ex.message {
                parts.push(m.clone());
            }
        }
        if !parts.is_empty() {
            sources.push((format!("failure:{}", f.task_path), parts.join("\n")));
        }
    }

    for r in &capsule.test_runs {
        if !is_failure_outcome(&r.outcome)
            && r.failure_message.is_none()
            && r.failure_stack.is_empty()
        {
            continue;
        }
        let mut parts = Vec::new();
        if let Some(ref msg) = r.failure_message {
            parts.push(msg.clone());
        }
        for frame in &r.failure_stack {
            parts.push(frame.clone());
        }
        for ex in &r.exception_chain {
            if let Some(ref t) = ex.r#type {
                parts.push(format!("{}: {}", t, ex.message.as_deref().unwrap_or("")));
            } else if let Some(ref m) = ex.message {
                parts.push(m.clone());
            }
        }
        if !parts.is_empty() {
            let label = format_test_id(r.class_name.as_deref(), &r.method_name);
            sources.push((format!("test:{label}"), parts.join("\n")));
        }
    }

    sources
}

fn parse_exception_type_from_message(msg: &str) -> Option<String> {
    let first_line = msg.lines().map(str::trim).find(|l| !l.is_empty())?;
    let (left, _) = first_line.split_once(':')?;
    let candidate = left.trim();
    if candidate.is_empty() || candidate.contains(char::is_whitespace) {
        return None;
    }
    let valid_chars = candidate
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '$'));
    if !valid_chars {
        return None;
    }
    let looks_like_exc = candidate.contains('.')
        || candidate.ends_with("Exception")
        || candidate.ends_with("Error")
        || candidate.ends_with("Throwable");
    if looks_like_exc {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn extract_assertion_fragment(raw: &str, exception_type: Option<&str>) -> Option<String> {
    let first_line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let fragment = if let Some(exc) = exception_type {
        first_line
            .strip_prefix(exc)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(first_line)
    } else if let Some(parsed_exc) = parse_exception_type_from_message(first_line) {
        first_line
            .strip_prefix(&parsed_exc)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(first_line)
    } else {
        first_line
    };
    if fragment.is_empty() {
        return None;
    }
    let mut end = fragment.len().min(160);
    while end > 0 && !fragment.is_char_boundary(end) {
        end -= 1;
    }
    let out = fragment[..end].trim();
    (!out.is_empty()).then(|| out.to_string())
}

fn find_py_extension_end(s: &str) -> Option<usize> {
    let mut search_from = 0;
    while let Some(rel) = s[search_from..].find(".py") {
        let end = search_from + rel + 3;
        let next_ch = s[end..].chars().next();
        if next_ch.is_none_or(|c| matches!(c, ':' | ',' | '"' | '\'' | ')' | ' ' | '\t')) {
            return Some(end);
        }
        search_from = end;
    }
    None
}

fn normalize_stack_frame(frame: &str) -> String {
    let trimmed = frame.trim().trim_start_matches("at ").trim();
    if trimmed.is_empty() {
        return String::new();
    }

    // Python traceback line: `File "/abs/path/to/test_race.py", line 42, in test_fn`
    if let Some(after_prefix) = trimmed.strip_prefix("File \"") {
        if let Some((path_raw, rest)) = after_prefix.split_once('"') {
            if let Some(py_end) = find_py_extension_end(path_raw) {
                let path_norm = path_raw[..py_end].replace('\\', "/");
                let basename = path_norm.rsplit('/').next().unwrap_or(&path_norm);
                if let Some(line_pos) = rest.find("line ") {
                    let after_line = rest[line_pos + 5..].trim_start();
                    let digits_len = after_line
                        .bytes()
                        .take_while(|b| b.is_ascii_digit())
                        .count();
                    if digits_len > 0 {
                        let line_num = &after_line[..digits_len];
                        let func = after_line[digits_len..]
                            .find(" in ")
                            .map(|i| after_line[digits_len + i + 4..].trim())
                            .filter(|f| !f.is_empty());
                        return match func {
                            Some(fn_name) => format!("{basename}:{line_num}:{fn_name}"),
                            None => format!("{basename}:{line_num}"),
                        };
                    }
                }
                return basename.to_string();
            }
        }
    }

    // Python frame `/abs/path/to/test_race.py:42:test_fn` or `C:\repo\tests\test_race.py:42:test_fn`
    if let Some(py_end) = find_py_extension_end(trimmed) {
        let path_part = &trimmed[..py_end];
        let suffix = &trimmed[py_end..];
        let path_norm = path_part.replace('\\', "/");
        if path_norm.contains('/') {
            let basename = path_norm.rsplit('/').next().unwrap_or(&path_norm);
            if !basename.is_empty() {
                return format!("{basename}{suffix}");
            }
        }
    }

    trimmed.to_string()
}

/// Extract an [`ExpectedSignature`] from the primary failure recorded in a [`CapsuleV1`].
///
/// Captures `exception_type`, top stack frames (`stack_contains`), and concise failure/assertion
/// message fragments (`assertion_contains`), returning `None` if nothing could be extracted.
pub fn extract_expected_signature_from_capsule(capsule: &CapsuleV1) -> Option<ExpectedSignature> {
    let mut ordered_runs: Vec<&CapsuleTestRun> = capsule.test_runs.iter().collect();
    ordered_runs.sort_by_key(|r| r.order);

    let failing_run = ordered_runs
        .iter()
        .copied()
        .find(|r| is_failure_outcome(&r.outcome))
        .or_else(|| {
            ordered_runs.iter().copied().find(|r| {
                r.failure_message.is_some()
                    || !r.failure_stack.is_empty()
                    || !r.exception_chain.is_empty()
            })
        });

    let primary_failure = capsule
        .failures
        .iter()
        .find(|f| f.kind == "test_failure" || f.kind == "test_suite_failure")
        .or_else(|| capsule.failures.first());

    let failing_task = capsule
        .tasks
        .iter()
        .find(|t| is_failure_outcome(&t.outcome));

    let mut sig = ExpectedSignature::default();

    // 1. Exception type from exception_chain, falling back to leading `ExcType: msg`.
    let chain_exc = failing_run
        .and_then(|r| {
            r.exception_chain
                .iter()
                .find_map(|ex| ex.r#type.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        })
        .or_else(|| {
            primary_failure.and_then(|f| {
                f.exception_chain
                    .iter()
                    .find_map(|ex| ex.r#type.as_deref().map(str::trim).filter(|s| !s.is_empty()))
            })
        })
        .or_else(|| {
            failing_task.and_then(|t| {
                t.exception_chain
                    .iter()
                    .find_map(|ex| ex.r#type.as_deref().map(str::trim).filter(|s| !s.is_empty()))
            })
        })
        .map(str::to_string);

    sig.exception_type = chain_exc.or_else(|| {
        failing_run
            .and_then(|r| r.failure_message.as_deref())
            .and_then(parse_exception_type_from_message)
            .or_else(|| {
                primary_failure
                    .and_then(|f| f.summary.as_deref())
                    .and_then(parse_exception_type_from_message)
            })
            .or_else(|| {
                failing_task
                    .and_then(|t| t.failure_summary.as_deref())
                    .and_then(parse_exception_type_from_message)
            })
    });

    // 2. Top non-framework stack frames from failure_stack (or summary lines).
    if let Some(run) = failing_run {
        for frame in &run.failure_stack {
            if is_framework_stack_frame(frame) {
                continue;
            }
            let norm = normalize_stack_frame(frame);
            if norm.is_empty() || is_framework_stack_frame(&norm) {
                continue;
            }
            if !sig.stack_contains.contains(&norm) {
                sig.stack_contains.push(norm);
            }
            if sig.stack_contains.len() >= 2 {
                break;
            }
        }
        if sig.stack_contains.is_empty() {
            if let Some(first_frame) = run
                .failure_stack
                .iter()
                .map(|f| normalize_stack_frame(f))
                .find(|f| !f.is_empty())
            {
                sig.stack_contains.push(first_frame);
            }
        }
    }
    if sig.stack_contains.is_empty() {
        if let Some(summary) = primary_failure.and_then(|f| f.summary.as_deref()) {
            for line in summary.lines().skip(1) {
                if is_framework_stack_frame(line) {
                    continue;
                }
                let norm = normalize_stack_frame(line);
                if norm.is_empty() || is_framework_stack_frame(&norm) {
                    continue;
                }
                if parse_file_and_line(&norm).is_some() || line.trim_start().starts_with("at ") {
                    if !sig.stack_contains.contains(&norm) {
                        sig.stack_contains.push(norm);
                    }
                    if sig.stack_contains.len() >= 2 {
                        break;
                    }
                }
            }
        }
    }

    // 3. Assertion / failure message fragment.
    let raw_msg = failing_run
        .and_then(|r| {
            r.failure_message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    r.exception_chain
                        .iter()
                        .find_map(|ex| ex.message.as_deref().map(str::trim).filter(|s| !s.is_empty()))
                })
        })
        .or_else(|| {
            primary_failure.and_then(|f| {
                f.exception_chain
                    .iter()
                    .find_map(|ex| ex.message.as_deref().map(str::trim).filter(|s| !s.is_empty()))
                    .or_else(|| {
                        f.summary
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
            })
        })
        .or_else(|| {
            failing_task.and_then(|t| {
                t.exception_chain
                    .iter()
                    .find_map(|ex| ex.message.as_deref().map(str::trim).filter(|s| !s.is_empty()))
                    .or_else(|| {
                        t.failure_summary
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
            })
        });

    if let Some(msg) = raw_msg {
        if let Some(frag) = extract_assertion_fragment(msg, sig.exception_type.as_deref()) {
            sig.assertion_contains.push(frag);
        }
    }

    if sig.is_empty() {
        None
    } else {
        Some(sig)
    }
}

fn matches_expected_signature_text(sig: &ExpectedSignature, text: &str) -> bool {
    if sig.is_empty() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if let Some(exc) = sig
        .exception_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !lower.contains(&exc.to_ascii_lowercase()) {
            return false;
        }
    }
    for item in &sig.stack_contains {
        let needle = item.trim().to_ascii_lowercase();
        if !needle.is_empty() && !lower.contains(&needle) {
            return false;
        }
    }
    for item in &sig.assertion_contains {
        let needle = item.trim().to_ascii_lowercase();
        if !needle.is_empty() && !lower.contains(&needle) {
            return false;
        }
    }
    if let Some(st) = sig
        .rpc_status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !lower.contains(&st.to_ascii_lowercase()) {
            return false;
        }
    }
    if let Some(m) = sig
        .rpc_method
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !lower.contains(&m.to_ascii_lowercase()) {
            return false;
        }
    }
    true
}

fn evaluate_signature_counts(
    effective_signature: Option<&ExpectedSignature>,
    victim: &str,
    uninstrumented_runs: &[UninstrumentedRunResult],
    order_probe: Option<&OrderProbeResult>,
    guided_outcome: Option<&GuidedCheckOutcome>,
    proof: Option<&CausalProof>,
    executor: &dyn ReproExecutor,
    store_dir: &Path,
) -> (usize, usize) {
    let Some(sig) = effective_signature.filter(|s| !s.is_empty()) else {
        return (0, 0);
    };

    let mut matched = 0usize;
    let mut unmatched = 0usize;

    for run in uninstrumented_runs {
        if run.runner_started.is_some() {
            match classify_victim_outcome(run, victim, Some(sig)) {
                VictimOutcome::FailedMatching => matched += 1,
                VictimOutcome::FailedUnmatched => unmatched += 1,
                _ if !run.failed_tests.is_empty() => unmatched += 1,
                _ => {}
            }
            continue;
        }
        if !run.passed {
            let combined = format!("{}\n{}", run.stdout, run.stderr);
            if matches_expected_signature_text(sig, &combined) {
                matched += 1;
            } else {
                unmatched += 1;
            }
        }
    }

    if let Some(op) = order_probe {
        // Stage 2 reruns of the recorded order are already counted above.
        for r in op.runs.iter().filter(|r| r.purpose != "recorded") {
            match r.victim_outcome {
                VictimOutcome::FailedMatching => matched += 1,
                VictimOutcome::FailedUnmatched => unmatched += 1,
                _ => {}
            }
        }
    }

    if let Some(go) = guided_outcome {
        let store = RunStore::new(store_dir.to_path_buf());
        for run_id in &go.failing_run_ids {
            if let Some(rec) = executor
                .load_run_record(run_id)
                .or_else(|| store.read_run_record(run_id).ok().map(|(r, _)| r))
            {
                if sig.matches_run(&rec) {
                    matched += 1;
                } else {
                    unmatched += 1;
                }
                continue;
            }

            if let Some(p) = proof {
                let matches_proof_run = p.original_run_id.as_deref() == Some(run_id.as_str())
                    || p.fail_twin
                        .as_ref()
                        .is_some_and(|ft| ft.run_id == *run_id);
                if matches_proof_run {
                    if let Some(b) = p.signature_matched {
                        if b {
                            matched += 1;
                        } else {
                            unmatched += 1;
                        }
                        continue;
                    }
                    if let Some(ref f) = p.fail_twin.as_ref().and_then(|ft| ft.failure.as_ref()) {
                        let loc_txt = f
                            .location
                            .as_ref()
                            .map(|l| {
                                format!(
                                    "{} {} {}",
                                    l.file,
                                    l.line.map(|n| n.to_string()).unwrap_or_default(),
                                    l.function.as_deref().unwrap_or_default()
                                )
                            })
                            .unwrap_or_default();
                        let text = format!("{}\n{}\n{}", f.kind, f.message, loc_txt);
                        if matches_expected_signature_text(sig, &text) {
                            matched += 1;
                        } else {
                            unmatched += 1;
                        }
                        continue;
                    }
                }
            }

            unmatched += 1;
        }
    }

    (matched, unmatched)
}

/// Runs of one order needed before it counts as a confirmed failing / passing order.
/// With 5/5 failing-order runs vs 5/5 isolated passes, one-sided Fisher's exact test yields
/// `p = 1 / C(10, 5) = 1/252 ≈ 0.00397 < ORDER_FISHER_ALPHA`.
const ORDER_CONFIRM_RUNS: usize = 5;
/// Maximum one-sided Fisher's exact test p-value required to prove order dependence.
const ORDER_FISHER_ALPHA: f64 = 0.01;
/// Upper bound on `[P, V]` pair probes spent confirming a polluter.
const MAX_POLLUTER_PAIR_PROBES: usize = 6;
/// Stack frames kept per uninstrumented failure.
const STACK_EXCERPT_LINES: usize = 12;

fn ln_factorial(n: usize) -> f64 {
    (2..=n).map(|k| (k as f64).ln()).sum()
}

fn ln_comb(n: usize, k: usize) -> f64 {
    if k > n {
        return f64::NEG_INFINITY;
    }
    if k == 0 || k == n {
        return 0.0;
    }
    ln_factorial(n) - ln_factorial(k) - ln_factorial(n - k)
}

/// Exact one-sided Fisher's exact test p-value testing whether the failure rate in the
/// non-isolated order (`order_fail / (order_fail + order_pass)`) exceeds the isolated
/// failure rate (`iso_fail / (iso_fail + iso_pass)`).
fn fisher_exact_one_sided_p(
    order_fail: usize,
    order_pass: usize,
    iso_fail: usize,
    iso_pass: usize,
) -> f64 {
    let r1 = order_fail + order_pass;
    let r2 = iso_fail + iso_pass;
    let c1 = order_fail + iso_fail;
    let n = r1 + r2;
    if r1 == 0 || r2 == 0 || n == 0 {
        return 1.0;
    }
    let denom = ln_comb(n, c1);
    let max_k = r1.min(c1);
    let mut p = 0.0f64;
    for k in order_fail..=max_k {
        let c1_minus_k = c1 - k;
        if c1_minus_k > r2 {
            continue;
        }
        p += (ln_comb(r1, k) + ln_comb(r2, c1_minus_k) - denom).exp();
    }
    p.clamp(0.0, 1.0)
}

fn is_python_test_id(id: &str) -> bool {
    id.contains("::")
        || id.contains('/')
        || id.contains('\\')
        || id.ends_with(".py")
        || id.contains(".py[")
        || id.contains(".py::")
}

/// Normalize a test identifier across JVM and Python runtimes.
///
/// Strips JVM method parameter signatures (such as `Class#method()` or `Class#method(int, String)`)
/// while preserving Python/pytest node IDs (including parentheses inside parametrized IDs such as
/// `test_demo.py::test_value[case(1)]`) intact.
pub fn normalize_test_id(id: &str) -> &str {
    let id = id.trim();
    if is_python_test_id(id) {
        return id;
    }
    let Some(paren_idx) = id.find('(') else {
        return id;
    };
    let prefix = &id[..paren_idx];
    if prefix.is_empty() || prefix.contains('[') || prefix.chars().any(char::is_whitespace) {
        return id;
    }
    let suffix = &id[paren_idx..];
    if let Some(close_idx) = suffix.find(')') {
        if suffix[close_idx + 1..].trim().is_empty() {
            return prefix.trim_end();
        }
    }
    id
}

fn is_class_level_victim(victim: &str) -> bool {
    let v = normalize_test_id(victim);
    !v.is_empty() && !v.contains('#') && !is_python_test_id(v)
}

/// `id` names the victim (`Class#method`), or a method of the victim class when the victim is a
/// bare class name.
pub fn test_id_matches_victim(id: &str, victim: &str) -> bool {
    let id = normalize_test_id(id);
    let v = normalize_test_id(victim);
    if id.is_empty() || v.is_empty() {
        return false;
    }
    id == v
        || (!v.contains('#')
            && !is_python_test_id(v)
            && id.strip_prefix(v).is_some_and(|rest| rest.starts_with('#')))
}

fn uninstrumented_failure_text(f: &UninstrumentedTestFailure) -> String {
    format!(
        "{}: {}\n{}",
        f.failure_class.as_deref().unwrap_or(""),
        f.message.as_deref().unwrap_or(""),
        f.stack_excerpt
    )
}

fn uninstrumented_failure_fingerprint(f: &UninstrumentedTestFailure) -> String {
    let class = f.failure_class.as_deref().unwrap_or("failure");
    match f.message.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => format!("{class}: {m}"),
        None => class.to_string(),
    }
}

fn victim_failures<'a>(
    run: &'a UninstrumentedRunResult,
    victim: &str,
) -> Vec<&'a UninstrumentedTestFailure> {
    let attributed: Vec<&'a UninstrumentedTestFailure> = run
        .failed_tests
        .iter()
        .filter(|f| test_id_matches_victim(&f.test_id, victim))
        .collect();
    if !attributed.is_empty() {
        return attributed;
    }
    // A single launched test whose failure the runner did not attribute to an id,
    // unless that test explicitly recorded a passing outcome.
    if run.order.len() <= 1
        && run.failed_tests.len() == 1
        && run.failed_tests[0].test_id.trim().is_empty()
        && !run
            .passed_tests
            .iter()
            .any(|t| test_id_matches_victim(t, victim))
    {
        vec![&run.failed_tests[0]]
    } else {
        Vec::new()
    }
}

fn select_victim_failure<'a>(
    run: &'a UninstrumentedRunResult,
    victim: &str,
    sig: Option<&ExpectedSignature>,
) -> Option<&'a UninstrumentedTestFailure> {
    let candidates = victim_failures(run, victim);
    if candidates.is_empty() {
        return None;
    }
    candidates
        .iter()
        .copied()
        .find(|f| failure_matches_expected_signature(f, run, sig))
        .or_else(|| candidates.first().copied())
}

fn parse_exception_header_type(header: &str) -> Option<String> {
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = match trimmed.split_once(':') {
        Some((left, _)) => left.trim(),
        None => trimmed,
    };
    if candidate.is_empty() || candidate.contains(char::is_whitespace) {
        return None;
    }
    let valid_chars = candidate
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '$'));
    if !valid_chars {
        return None;
    }
    let looks_like_exc = candidate.ends_with("Exception")
        || candidate.ends_with("Error")
        || candidate.ends_with("Throwable")
        || candidate.ends_with("Failure")
        || (candidate.contains('.')
            && candidate
                .rsplit('.')
                .next()
                .is_some_and(|last| last.starts_with(|c: char| c.is_ascii_uppercase())));
    looks_like_exc.then(|| candidate.to_string())
}

fn strip_leading_message_from_stack<'a>(
    stack: &'a str,
    f: &UninstrumentedTestFailure,
) -> &'a str {
    let Some(msg) = f
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return stack;
    };
    let trimmed_stack = stack.trim_start();
    if let Some(fc) = f
        .failure_class
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(rest) = trimmed_stack
            .strip_prefix(fc)
            .and_then(|r| r.strip_prefix(':'))
        {
            if let Some(after) = rest.trim_start().strip_prefix(msg) {
                return after;
            }
        }
    }
    if let Some(after) = trimmed_stack.strip_prefix(msg) {
        return after;
    }
    stack
}

fn structured_failure_exception_types(f: &UninstrumentedTestFailure) -> Vec<String> {
    let mut types = Vec::new();
    if let Some(fc) = f
        .failure_class
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        types.push(fc.to_string());
    } else if let Some(msg_exc) = f
        .message
        .as_deref()
        .and_then(parse_exception_type_from_message)
    {
        types.push(msg_exc);
    } else if let Some(top_exc) = f
        .stack_excerpt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .filter(|l| {
            !l.starts_with("at ")
                && !l.starts_with("... ")
                && !l.starts_with("Caused by:")
                && !l.starts_with("Suppressed:")
        })
        .and_then(parse_exception_header_type)
    {
        types.push(top_exc);
    }

    let stack_body = strip_leading_message_from_stack(&f.stack_excerpt, f);
    for line in stack_body.lines() {
        let trimmed = line.trim();
        if let Some(after) = trimmed.strip_prefix("Caused by:") {
            if let Some(cause_exc) = parse_exception_header_type(after.trim()) {
                if !types.iter().any(|t| t.eq_ignore_ascii_case(&cause_exc)) {
                    types.push(cause_exc);
                }
            }
        }
    }
    types
}

fn exception_type_matches(expected: &str, observed: &str) -> bool {
    let exp = expected.trim().to_ascii_lowercase();
    let obs = observed.trim().to_ascii_lowercase();
    if exp.is_empty() || obs.is_empty() {
        return false;
    }
    if obs == exp {
        return true;
    }
    if !exp.contains('.') && obs.rsplit('.').next() == Some(exp.as_str()) {
        return true;
    }
    if !obs.contains('.') && exp.rsplit('.').next() == Some(obs.as_str()) {
        return true;
    }
    false
}

fn structured_exception_contradicts_signature(
    f: &UninstrumentedTestFailure,
    sig: &ExpectedSignature,
) -> bool {
    let Some(expected_exc) = sig
        .exception_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let observed = structured_failure_exception_types(f);
    if observed.is_empty() {
        return false;
    }
    !observed
        .iter()
        .any(|obs| exception_type_matches(expected_exc, obs))
}

fn can_fallback_to_process_output(
    f: &UninstrumentedTestFailure,
    run: &UninstrumentedRunResult,
) -> bool {
    if !f.stack_excerpt.trim().is_empty()
        || run.failed_tests.len() != 1
        || !run.passed_tests.is_empty()
        || run.tests_executed.is_some_and(|n| n > 1)
    {
        return false;
    }
    if run.order.len() != 1 {
        return false;
    }
    let only_test = &run.order[0];
    if is_class_level_victim(only_test) && run.tests_executed != Some(1) {
        return false;
    }
    let fid = f.test_id.trim();
    fid.is_empty()
        || test_id_matches_victim(fid, only_test)
        || test_id_matches_victim(only_test, fid)
}

fn failure_matches_expected_signature(
    f: &UninstrumentedTestFailure,
    run: &UninstrumentedRunResult,
    sig: Option<&ExpectedSignature>,
) -> bool {
    let Some(sig) = sig.filter(|s| !s.is_empty()) else {
        return true;
    };
    if structured_exception_contradicts_signature(f, sig) {
        return false;
    }
    let failure_text = uninstrumented_failure_text(f);
    let mut matched = matches_expected_signature_text(sig, &failure_text);
    if !matched && can_fallback_to_process_output(f, run) {
        let combined = format!("{failure_text}\n{}\n{}", run.stdout, run.stderr);
        matched = matches_expected_signature_text(sig, &combined);
    }
    matched
}

fn classify_class_level_victim_without_attributed_failure(
    run: &UninstrumentedRunResult,
    victim: &str,
    sig: Option<&ExpectedSignature>,
) -> VictimOutcome {
    let any_victim_passed = run
        .passed_tests
        .iter()
        .any(|t| test_id_matches_victim(t, victim));
    let unattributed_failures: Vec<&UninstrumentedTestFailure> = run
        .failed_tests
        .iter()
        .filter(|f| f.test_id.trim().is_empty())
        .collect();
    let other_attributed_failure = run
        .failed_tests
        .iter()
        .any(|f| !f.test_id.trim().is_empty() && !test_id_matches_victim(&f.test_id, victim));
    let victim_only_order = if run.order.is_empty() {
        !other_attributed_failure
            && run
                .passed_tests
                .iter()
                .all(|t| test_id_matches_victim(t, victim))
    } else {
        run.order.iter().all(|t| test_id_matches_victim(t, victim))
    };
    let all_ordered_victim_methods_passed = run
        .order
        .iter()
        .filter(|t| test_id_matches_victim(t, victim) && normalize_test_id(t).contains('#'))
        .all(|t| {
            let nt = normalize_test_id(t);
            run.passed_tests.iter().any(|p| normalize_test_id(p) == nt)
        });
    let aggregate_launch_ok = run.passed && run.exit_code.is_none_or(|c| c == 0);

    if any_victim_passed {
        let affirmative_aggregate_pass = unattributed_failures.is_empty()
            && all_ordered_victim_methods_passed
            && ((aggregate_launch_ok && run.failed_tests.is_empty())
                || (!victim_only_order && other_attributed_failure));
        if affirmative_aggregate_pass {
            return VictimOutcome::Passed;
        }
        if victim_only_order
            && !unattributed_failures.is_empty()
            && sig.is_some_and(|s| !s.is_empty())
            && unattributed_failures
                .iter()
                .all(|f| !failure_matches_expected_signature(f, run, sig))
        {
            return VictimOutcome::FailedUnmatched;
        }
        return VictimOutcome::Unknown;
    }

    if victim_only_order && !unattributed_failures.is_empty() {
        if sig.is_some_and(|s| !s.is_empty())
            && unattributed_failures
                .iter()
                .all(|f| !failure_matches_expected_signature(f, run, sig))
        {
            return VictimOutcome::FailedUnmatched;
        }
        return VictimOutcome::Unknown;
    }

    VictimOutcome::NotEntered
}

/// Classify the victim's outcome in one uninstrumented launch from the structured evidence only:
/// the process exit status alone never makes a failure.
pub fn classify_victim_outcome(
    run: &UninstrumentedRunResult,
    victim: &str,
    sig: Option<&ExpectedSignature>,
) -> VictimOutcome {
    if run.timed_out {
        return VictimOutcome::TimedOut;
    }
    if run.launch_error.is_some() || run.runner_started == Some(false) {
        return VictimOutcome::LaunchError;
    }
    if run.runner_started.is_none() {
        return VictimOutcome::Unknown;
    }
    if let Some(f) = select_victim_failure(run, victim, sig) {
        return if failure_matches_expected_signature(f, run, sig) {
            VictimOutcome::FailedMatching
        } else {
            VictimOutcome::FailedUnmatched
        };
    }
    if is_class_level_victim(victim) {
        return classify_class_level_victim_without_attributed_failure(run, victim, sig);
    }
    if run.passed_tests.iter().any(|t| test_id_matches_victim(t, victim)) {
        return VictimOutcome::Passed;
    }
    VictimOutcome::NotEntered
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum VictimIsolationScope {
    Concrete {
        oracle_victim: String,
        isolated_order: Vec<String>,
    },
    WholeClass {
        oracle_victim: String,
        isolated_order: Vec<String>,
    },
    Ambiguous {
        failing_ids: Vec<String>,
    },
    Missing,
}

fn resolve_victim_isolation(
    victim: &str,
    test_order: &[String],
    runs: &[UninstrumentedRunResult],
    sig: Option<&ExpectedSignature>,
) -> VictimIsolationScope {
    let matching_entries: Vec<String> = test_order
        .iter()
        .filter(|t| test_id_matches_victim(t, victim))
        .cloned()
        .collect();
    if matching_entries.is_empty() {
        return VictimIsolationScope::Missing;
    }
    if matching_entries.len() == 1 {
        return VictimIsolationScope::Concrete {
            oracle_victim: victim.to_string(),
            isolated_order: matching_entries,
        };
    }

    let mut concrete_in_order: BTreeSet<String> = BTreeSet::new();
    let mut concrete_unmatched_order: BTreeSet<String> = BTreeSet::new();
    for run in runs {
        if run.timed_out || run.launch_error.is_some() || run.runner_started != Some(true) {
            continue;
        }
        for f in &run.failed_tests {
            if !test_id_matches_victim(&f.test_id, victim) {
                continue;
            }
            if !failure_matches_expected_signature(f, run, sig) {
                continue;
            }
            let norm = normalize_test_id(&f.test_id);
            if norm.contains('#') {
                if let Some(entry) = matching_entries
                    .iter()
                    .find(|e| normalize_test_id(e) == norm)
                {
                    concrete_in_order.insert(entry.clone());
                } else {
                    concrete_unmatched_order.insert(norm.to_string());
                }
            }
        }
    }

    if concrete_in_order.len() + concrete_unmatched_order.len() > 1 {
        let mut all_ids: Vec<String> = concrete_in_order
            .into_iter()
            .chain(concrete_unmatched_order)
            .collect();
        all_ids.sort();
        all_ids.dedup();
        return VictimIsolationScope::Ambiguous {
            failing_ids: all_ids,
        };
    }

    if concrete_in_order.len() == 1 && concrete_unmatched_order.is_empty() {
        let entry = concrete_in_order.into_iter().next().unwrap();
        return VictimIsolationScope::Concrete {
            oracle_victim: entry.clone(),
            isolated_order: vec![entry],
        };
    }

    if !concrete_unmatched_order.is_empty() {
        return VictimIsolationScope::Ambiguous {
            failing_ids: concrete_unmatched_order.into_iter().collect(),
        };
    }

    VictimIsolationScope::WholeClass {
        oracle_victim: victim.to_string(),
        isolated_order: matching_entries,
    }
}

fn parse_jvm_stack_frame(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    let (has_at, body) = if let Some(after_at) = trimmed.strip_prefix("at ") {
        (true, after_at.trim_start())
    } else {
        (false, trimmed)
    };
    let paren_open = body.find('(')?;
    let paren_close = body.rfind(')')?;
    if paren_close <= paren_open {
        return None;
    }
    let trailing = body[paren_close + 1..].trim();
    if !trailing.is_empty() && !(has_at && (trailing.starts_with("~[") || trailing.starts_with('[')))
    {
        return None;
    }
    let mut qual = body[..paren_open].trim();
    if qual.is_empty() || qual.chars().any(char::is_whitespace) || qual.contains(':') {
        return None;
    }
    if !has_at {
        // Without an `at ` prefix, require a plausible Java source/native location inside `(...)`
        // so exception messages like `Foo.bar()` are never mistaken for stack frames.
        let loc = body[paren_open + 1..paren_close].trim();
        let valid_loc = loc == "Native Method"
            || loc == "Unknown Source"
            || loc.split_once(':').is_some_and(|(f, n)| {
                !f.is_empty()
                    && !f.chars().any(char::is_whitespace)
                    && !n.is_empty()
                    && n.chars().all(|c| c.is_ascii_digit())
            })
            || (!loc.chars().any(char::is_whitespace)
                && (loc.ends_with(".java")
                    || loc.ends_with(".kt")
                    || loc.ends_with(".scala")
                    || loc.ends_with(".groovy")));
        if !valid_loc {
            return None;
        }
    }
    if let Some((_, rest)) = qual.rsplit_once('/') {
        qual = rest;
    }
    let (class_name, method_name) = qual.rsplit_once('.')?;
    if class_name.is_empty() || method_name.is_empty() {
        return None;
    }
    Some((class_name, method_name))
}

fn failure_class_matches_worker(
    event_class: Option<&str>,
    worker_class: Option<&str>,
) -> bool {
    match (
        event_class.map(str::trim).filter(|s| !s.is_empty()),
        worker_class.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(a), Some(b)) => exception_type_matches(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn jvm_test_class_and_method(test_id: &str) -> Option<(&str, &str)> {
    let norm = normalize_test_id(test_id);
    if is_python_test_id(norm) {
        return None;
    }
    let (c, m_raw) = norm.split_once('#')?;
    let c = c.trim();
    let m = m_raw.split('[').next().unwrap_or(m_raw).trim();
    (!c.is_empty() && !m.is_empty()).then_some((c, m))
}

/// Fill the structured evidence fields of `result` from what the uninstrumented `RewindRunner`
/// leaves in its run directory when launched with `REWIND_RUN_DIR=<run_dir>` (no agent needed):
/// `events.jsonl` (`RUN_START`, then one `ASSERTION_ENTRY` per finished test whose `detail` is the
/// assertion failure class, or empty for a pass) and `.worker_result.json` (first failure class,
/// message and stack trace, `targetReached`, setup `firstBlocker`).
///
/// Limits: a test that fails with a non-assertion exception gets no `ASSERTION_ENTRY`; only the
/// first failure of the launch is then attributed (by the launched test's stack frame, or to the
/// single launched test). `order` is the launched test order.
pub fn apply_uninstrumented_run_dir_evidence(
    result: &mut UninstrumentedRunResult,
    run_dir: &Path,
    order: &[String],
) {
    result.order = order.to_vec();
    let mut started = false;
    let mut passed: Vec<String> = Vec::new();
    let mut failed: Vec<UninstrumentedTestFailure> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(run_dir.join("events.jsonl")) {
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").trim();
            if field("kind") == "RUN_START" {
                started = true;
            }
            if field("op") != "ASSERTION_ENTRY" || field("res").is_empty() {
                continue;
            }
            started = true;
            let id = field("res").to_string();
            let detail = field("detail");
            if failed.iter().any(|f| f.test_id == id) {
                continue;
            }
            if detail.is_empty() {
                if !passed.contains(&id) {
                    passed.push(id);
                }
            } else {
                passed.retain(|p| p != &id);
                failed.push(UninstrumentedTestFailure {
                    test_id: id,
                    failure_class: Some(detail.to_string()),
                    ..Default::default()
                });
            }
        }
    }

    let worker: Option<serde_json::Value> =
        std::fs::read_to_string(run_dir.join(".worker_result.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
    let mut not_reached: Option<String> = None;
    if let Some(w) = &worker {
        started = true;
        let field = |k: &str| {
            w.get(k)
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_string)
        };
        let status = field("status").unwrap_or_default();
        let class = field("failureClass");
        let msg = field("failureMessage");
        let stack_full = field("stackTrace").unwrap_or_default();
        let stack = if stack_full.is_empty() {
            String::new()
        } else {
            let lines: Vec<&str> = stack_full.lines().collect();
            crate::gradle::failure::truncate_stack_keep_causes(&lines, STACK_EXCERPT_LINES).0
        };
        let target_reached = w.get("targetReached").and_then(|x| x.as_bool());
        if target_reached == Some(false) && passed.is_empty() && failed.is_empty() {
            let blocker = w.get("firstBlocker");
            let b = |k: &str| {
                blocker
                    .and_then(|b| b.get(k))
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(str::to_string)
            };
            let what = match (b("exceptionType").or(class), b("message").or(msg)) {
                (Some(t), Some(m)) => format!("{t}: {m}"),
                (Some(t), None) => t,
                (None, Some(m)) => m,
                (None, None) => format!("status={status}"),
            };
            let phase = b("phase").map(|p| format!(" during {p}")).unwrap_or_default();
            not_reached = Some(format!("test runner never entered a test{phase} ({what})"));
        } else if status != "pass" && (class.is_some() || msg.is_some()) {
            let frames: Vec<(&str, &str)> = stack_full
                .lines()
                .filter_map(parse_jvm_stack_frame)
                .collect();
            let mut frame_matches: Vec<String> = Vec::new();
            for t in order {
                if let Some((c, m)) = jvm_test_class_and_method(t) {
                    if frames.iter().any(|&(fc, fm)| fc == c && fm == m)
                        && !frame_matches.iter().any(|existing| existing == t)
                    {
                        frame_matches.push(t.clone());
                    }
                } else if is_class_level_victim(t) {
                    let cls = normalize_test_id(t);
                    for &(fc, fm) in &frames {
                        if fc == cls && fm != "<init>" && fm != "<clinit>" {
                            let cand = format!("{fc}#{fm}");
                            if !frame_matches.iter().any(|existing| existing == &cand) {
                                frame_matches.push(cand);
                            }
                        }
                    }
                }
            }
            let unenriched_class_matches: Vec<usize> = failed
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    f.message.is_none()
                        && failure_class_matches_worker(
                            f.failure_class.as_deref(),
                            class.as_deref(),
                        )
                })
                .map(|(i, _)| i)
                .collect();
            let unique_class_fail = (unenriched_class_matches.len() == 1)
                .then(|| unenriched_class_matches[0]);

            let frame_owner = if frame_matches.len() == 1 {
                let candidate = frame_matches.into_iter().next().unwrap();
                let conflicts_with_pass = passed
                    .iter()
                    .any(|p| test_id_matches_victim(p, &candidate));
                let conflicts_with_fail = !failed
                    .iter()
                    .any(|f| test_id_matches_victim(&f.test_id, &candidate))
                    && unique_class_fail.is_some();
                if conflicts_with_pass || conflicts_with_fail {
                    None
                } else {
                    Some(candidate)
                }
            } else {
                None
            };

            let idx = match &frame_owner {
                Some(owner) => failed
                    .iter()
                    .position(|f| test_id_matches_victim(&f.test_id, owner)),
                None => unique_class_fail,
            };
            match idx {
                Some(i) => {
                    let f = &mut failed[i];
                    if f.failure_class.is_none() {
                        f.failure_class = class;
                    }
                    f.message = msg;
                    f.stack_excerpt = stack;
                }
                None if frame_owner.is_none()
                    && !unenriched_class_matches.is_empty() =>
                {
                    // Multiple tests already failed with the same class in events.jsonl and
                    // ownership of `.worker_result.json` is ambiguous: preserve explicit per-test
                    // failures without inventing a duplicate entry or guessing which one failed.
                }
                None => {
                    let single_fallback = (order.len() == 1)
                        .then(|| order[0].clone())
                        .filter(|id| {
                            !passed.iter().any(|p| test_id_matches_victim(p, id))
                                && !frames.iter().any(|&(fc, fm)| {
                                    passed.iter().any(|p| {
                                        jvm_test_class_and_method(p)
                                            .is_some_and(|(pc, pm)| pc == fc && pm == fm)
                                    })
                                })
                        });
                    let test_id = frame_owner.or(single_fallback).unwrap_or_default();
                    failed.push(UninstrumentedTestFailure {
                        test_id,
                        failure_class: class,
                        message: msg,
                        stack_excerpt: stack,
                    });
                }
            }
        }
    }

    let executed: BTreeSet<&str> = passed
        .iter()
        .map(String::as_str)
        .chain(failed.iter().map(|f| f.test_id.as_str()))
        .filter(|s| !s.is_empty())
        .collect();
    let tests_executed = executed.len();
    result.runner_started = Some(started);
    result.tests_executed = Some(tests_executed);
    result.passed_tests = passed;
    result.failed_tests = failed;
    if result.timed_out {
        return;
    }
    let exit = result
        .exit_code
        .map(|c| format!("exit code {c}"))
        .unwrap_or_else(|| "killed by a signal".to_string());
    if let Some(reason) = not_reached {
        result.launch_error = Some(reason);
    } else if !started {
        result.launch_error = Some(format!("JVM exited ({exit}) before the test runner started"));
    } else if worker.is_none() && tests_executed == 0 && result.failed_tests.is_empty() {
        result.launch_error = Some(format!(
            "test runner exited ({exit}) without recording a result or finishing a test"
        ));
    }
}

fn stderr_tail(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let tail = lines[lines.len().saturating_sub(4)..].join(" | ");
    if tail.chars().count() > 600 {
        let skip = tail.chars().count() - 600;
        format!("...{}", tail.chars().skip(skip).collect::<String>())
    } else {
        tail
    }
}

fn recorded_predecessors(recorded: &[String], isolated_entries: &[String]) -> Vec<String> {
    let iso_set: BTreeSet<&str> = isolated_entries.iter().map(String::as_str).collect();
    let Some(last_iso_pos) = recorded.iter().rposition(|t| iso_set.contains(t.as_str())) else {
        return Vec::new();
    };
    recorded[..last_iso_pos]
        .iter()
        .filter(|t| !iso_set.contains(t.as_str()))
        .cloned()
        .collect()
}

fn shuffled_order(order: &[String], isolated_entries: &[String], seed: u64) -> Vec<String> {
    let mut preds = recorded_predecessors(order, isolated_entries);
    let mut rng = crate::prng::SplitMix64::new(seed);
    for i in (1..preds.len()).rev() {
        let j = (rng.next_u64() % (i as u64 + 1)) as usize;
        preds.swap(i, j);
    }
    preds.extend(isolated_entries.iter().cloned());
    preds
}

struct OrderProber<'a> {
    executor: &'a dyn ReproExecutor,
    plan: &'a ReproLaunchPlan,
    oracle_victim: String,
    sig: Option<&'a ExpectedSignature>,
    runs: Vec<OrderProbeRun>,
    results: Vec<UninstrumentedRunResult>,
    launched: usize,
}

impl OrderProber<'_> {
    fn record(
        &mut self,
        order: Vec<String>,
        run_id: String,
        purpose: &str,
        o: VictimOutcome,
        raw: UninstrumentedRunResult,
    ) {
        self.runs.push(OrderProbeRun {
            order,
            run_id,
            purpose: purpose.to_string(),
            victim_outcome: o,
            victim_entered: o.victim_entered(),
        });
        self.results.push(raw);
    }

    fn launch(&mut self, order: Vec<String>, purpose: &str) -> Result<VictimOutcome> {
        let mut p = self.plan.clone();
        p.test_order = order.clone();
        let r = self.executor.run_uninstrumented(&p)?;
        let o = classify_victim_outcome(&r, &self.oracle_victim, self.sig);
        self.launched += 1;
        let id = format!("order-{}", self.launched);
        self.record(order, id, purpose, o, r);
        Ok(o)
    }

    fn reclassify_all(&mut self, new_oracle_victim: &str) {
        self.oracle_victim = new_oracle_victim.to_string();
        for (probe_run, raw) in self.runs.iter_mut().zip(self.results.iter()) {
            let o = classify_victim_outcome(raw, &self.oracle_victim, self.sig);
            probe_run.victim_outcome = o;
            probe_run.victim_entered = o.victim_entered();
        }
    }

    fn count(&self, order: &[String], isolated: bool, o: VictimOutcome) -> usize {
        self.runs
            .iter()
            .filter(|r| {
                r.order == order && (r.purpose == "isolated") == isolated && r.victim_outcome == o
            })
            .count()
    }
}

/// Measure order dependence of the victim with uninstrumented launches and the same victim-specific
/// oracle as Stage 2. `FlakeProven { Order }` needs the victim to fail with the matching failure in
/// one order at least `ORDER_CONFIRM_RUNS` (5) times (never passing there), pass alone at least
/// `ORDER_CONFIRM_RUNS` (5) times (never failing alone), and achieve statistical separation under a
/// one-sided Fisher's exact test (`p < ORDER_FISHER_ALPHA`). A polluter is named only after `[P, V]`
/// fails, `[V]` passes and the other predecessors without `P` pass; otherwise it stays `None`.
fn measure_order_dependence(
    executor: &dyn ReproExecutor,
    plan: &ReproLaunchPlan,
    sig: Option<&ExpectedSignature>,
    recorded_runs: &[UninstrumentedRunResult],
    prior_isolated: &[UninstrumentedRunResult],
    order_seeds: u64,
) -> Result<OrderProbeResult> {
    let victim = plan.target.as_str();
    let recorded = plan.test_order.clone();
    let mut res = OrderProbeResult::default();
    let initial_scope = resolve_victim_isolation(victim, &recorded, recorded_runs, sig);
    let (mut oracle_victim, mut iso_order) = match initial_scope {
        VictimIsolationScope::Missing => {
            res.detail = "Recorded fork order does not contain the victim; no order to probe.".into();
            return Ok(res);
        }
        VictimIsolationScope::Ambiguous { failing_ids } => {
            res.detail = format!(
                "Class-level victim {victim} failed across multiple methods ({}); refusing single-method isolation.",
                failing_ids.join(", ")
            );
            return Ok(res);
        }
        VictimIsolationScope::Concrete {
            oracle_victim,
            isolated_order,
        }
        | VictimIsolationScope::WholeClass {
            oracle_victim,
            isolated_order,
        } => (oracle_victim, isolated_order),
    };

    if recorded_predecessors(&recorded, &iso_order).is_empty() {
        res.detail = "Recorded fork order has no test before the victim; no order to probe.".into();
        return Ok(res);
    }

    let mut prober = OrderProber {
        executor,
        plan,
        oracle_victim: oracle_victim.clone(),
        sig,
        runs: Vec::new(),
        results: Vec::new(),
        launched: 0,
    };
    for (i, r) in recorded_runs.iter().enumerate() {
        let o = classify_victim_outcome(r, &oracle_victim, sig);
        prober.record(
            recorded.clone(),
            format!("uninstrumented-{}", i + 1),
            "recorded",
            o,
            r.clone(),
        );
    }
    for (i, r) in prior_isolated.iter().enumerate() {
        let o = classify_victim_outcome(r, &oracle_victim, sig);
        prober.record(
            iso_order.clone(),
            format!("isolated-{}", i + 1),
            "isolated",
            o,
            r.clone(),
        );
    }

    let mut failing_order = (prober.count(&recorded, false, VictimOutcome::FailedMatching) > 0)
        .then(|| recorded.clone());
    let mut shuffles_tried = 0usize;
    if failing_order.is_none() {
        let mut tried: BTreeSet<Vec<String>> = BTreeSet::from([recorded.clone()]);
        for seed in 1..=order_seeds {
            let o = shuffled_order(&recorded, &iso_order, seed);
            if !tried.insert(o.clone()) {
                continue;
            }
            shuffles_tried += 1;
            if prober.launch(o.clone(), "shuffled")? == VictimOutcome::FailedMatching {
                failing_order = Some(o);
                break;
            }
        }
        if failing_order.is_some() {
            // Re-resolve isolation scope using non-isolated failure evidence (in case Stage 2
            // had 0 failures and a shuffled order first revealed the failing concrete method).
            let non_iso_results: Vec<UninstrumentedRunResult> = prober
                .runs
                .iter()
                .zip(prober.results.iter())
                .filter(|(meta, _)| meta.purpose != "isolated")
                .map(|(_, raw)| raw.clone())
                .collect();
            match resolve_victim_isolation(victim, &recorded, &non_iso_results, sig) {
                VictimIsolationScope::Ambiguous { failing_ids } => {
                    res.detail = format!(
                        "Class-level victim {victim} failed across multiple methods ({}); refusing single-method isolation.",
                        failing_ids.join(", ")
                    );
                    res.runs = prober.runs;
                    return Ok(res);
                }
                VictimIsolationScope::Concrete {
                    oracle_victim: concrete_oracle,
                    isolated_order: concrete_iso,
                } if concrete_oracle != oracle_victim || concrete_iso != iso_order => {
                    oracle_victim = concrete_oracle;
                    iso_order = concrete_iso;
                    prober.reclassify_all(&oracle_victim);
                    // Discard any prior_isolated entries targeting the broader set cleanly if mismatched.
                    prober.runs.retain(|r| r.purpose != "isolated" || r.order == iso_order);
                    while prober.results.len() > prober.runs.len() {
                        prober.results.pop();
                    }
                    failing_order = (prober.count(&recorded, false, VictimOutcome::FailedMatching) > 0)
                        .then(|| recorded.clone())
                        .or(failing_order);
                }
                _ => {}
            }
        }
    }
    let Some(fo) = failing_order else {
        res.shuffled_passes = prober
            .runs
            .iter()
            .filter(|r| r.purpose != "isolated" && r.victim_outcome == VictimOutcome::Passed)
            .count();
        res.detail = format!(
            "Victim {victim} never failed with the capsule failure in the recorded order ({} run(s)) or in {shuffles_tried} distinct shuffled order(s); no order dependence measured.",
            recorded_runs.len()
        );
        res.runs = prober.runs;
        return Ok(res);
    };

    let purpose = if fo == recorded { "recorded_confirm" } else { "shuffled" };
    let iso_failed = |prober: &OrderProber<'_>| {
        prober.count(&iso_order, true, VictimOutcome::FailedMatching)
            + prober.count(&iso_order, true, VictimOutcome::FailedUnmatched)
    };
    let mut extra = 0usize;
    while prober.count(&fo, false, VictimOutcome::FailedMatching) < ORDER_CONFIRM_RUNS
        && prober.count(&fo, false, VictimOutcome::Passed) == 0
        && iso_failed(&prober) == 0
        && extra < ORDER_CONFIRM_RUNS
    {
        prober.launch(fo.clone(), purpose)?;
        extra += 1;
    }
    while prober.runs.iter().filter(|r| r.purpose == "isolated").count() < ORDER_CONFIRM_RUNS
        && iso_failed(&prober) == 0
    {
        prober.launch(iso_order.clone(), "isolated")?;
    }

    let order_fail = prober.count(&fo, false, VictimOutcome::FailedMatching);
    let order_pass = prober.count(&fo, false, VictimOutcome::Passed);
    let order_total = prober
        .runs
        .iter()
        .filter(|r| r.order == fo && r.purpose != "isolated")
        .count();
    let iso_runs = prober.runs.iter().filter(|r| r.purpose == "isolated").count();
    let iso_pass = prober.count(&iso_order, true, VictimOutcome::Passed);
    let iso_fail = iso_failed(&prober);
    let fisher_p = fisher_exact_one_sided_p(order_fail, order_pass, iso_fail, iso_pass);

    res.failing_order = fo.clone();
    res.shuffled_failures = order_fail;
    res.shuffled_passes = order_pass;
    res.isolated_passes = iso_pass;
    res.isolated_failures = iso_fail;
    res.isolated_passed = (iso_runs > 0).then_some(iso_pass > 0 && iso_fail == 0);
    res.order_dependent = order_fail >= ORDER_CONFIRM_RUNS
        && order_pass == 0
        && iso_pass >= ORDER_CONFIRM_RUNS
        && iso_fail == 0
        && fisher_p < ORDER_FISHER_ALPHA;
    let measured = format!(
        "victim {oracle_victim} failed with the capsule failure in {order_fail}/{order_total} run(s) of order [{}] and passed alone {iso_pass}/{iso_runs} (Fisher exact one-sided p={fisher_p:.4})",
        fo.join(", ")
    );

    if !res.order_dependent {
        res.detail = format!("Order dependence not proven: {measured}.");
        res.runs = prober.runs;
        return Ok(res);
    }

    let recorded_preds = recorded_predecessors(&recorded, &iso_order);
    let recorded_pred_set: BTreeSet<&str> = recorded_preds.iter().map(String::as_str).collect();
    let iso_set: BTreeSet<&str> = iso_order.iter().map(String::as_str).collect();
    let preds: Vec<String> = match fo.iter().rposition(|t| iso_set.contains(t.as_str())) {
        Some(last_iso_pos) => fo[..last_iso_pos]
            .iter()
            .filter(|t| !iso_set.contains(t.as_str()) && recorded_pred_set.contains(t.as_str()))
            .cloned()
            .collect(),
        None => Vec::new(),
    };
    let mut polluter_note = "polluter: none (unconfirmed)".to_string();
    if preds.len() == 1 {
        let mut expected_pair = vec![preds[0].clone()];
        expected_pair.extend(iso_order.iter().cloned());
        if fo == expected_pair {
            // The failing order is literally [P, V] and [V] alone passes.
            res.polluter = Some(preds[0].clone());
            polluter_note = format!(
                "polluter: {} (confirmed: [{}, V] failed {order_fail}x, [V] passed {iso_pass}x)",
                preds[0], preds[0]
            );
        } else {
            let p = &preds[0];
            if prober.launch(expected_pair, "pair")? == VictimOutcome::FailedMatching {
                res.polluter = Some(p.clone());
                polluter_note = format!(
                    "polluter: {p} (confirmed: [{p}, V] failed, [V] passed {iso_pass}x)"
                );
            } else {
                polluter_note = format!(
                    "polluter: none (unconfirmed: [{p}, V] did not fail with the capsule failure)"
                );
            }
        }
    } else if !preds.is_empty() {
        for p in preds.iter().rev().take(MAX_POLLUTER_PAIR_PROBES) {
            let mut pair = vec![p.clone()];
            pair.extend(iso_order.iter().cloned());
            if prober.launch(pair, "pair")? != VictimOutcome::FailedMatching {
                continue;
            }
            let mut others: Vec<String> = preds.iter().filter(|t| *t != p).cloned().collect();
            others.extend(iso_order.iter().cloned());
            if prober.launch(others, "complement")? == VictimOutcome::Passed {
                res.polluter = Some(p.clone());
                polluter_note = format!(
                    "polluter: {p} (confirmed: [{p}, V] failed, [V] passed, the other {} predecessor(s) with V passed)",
                    preds.len() - 1
                );
            } else {
                polluter_note = format!(
                    "polluter: none (unconfirmed: [{p}, V] failed but the other predecessors with V also failed; several polluters)"
                );
            }
            break;
        }
    }
    res.detail = format!("Order dependence proven: {measured}; {polluter_note}.");
    res.runs = prober.runs;
    Ok(res)
}

/// Split guided failing runs into those matching the capsule's expected signature and incidental
/// ones. Without a signature every failure is kept as a candidate (nothing to compare against); a
/// run whose record cannot be read is incidental (its failure cannot be verified).
fn split_guided_failures(
    guided: &GuidedCheckOutcome,
    sig: Option<&ExpectedSignature>,
    executor: &dyn ReproExecutor,
    store_dir: &Path,
) -> (Vec<String>, Vec<String>) {
    let Some(sig) = sig.filter(|s| !s.is_empty()) else {
        return (guided.failing_run_ids.clone(), Vec::new());
    };
    let store = RunStore::new(store_dir.to_path_buf());
    guided.failing_run_ids.iter().cloned().partition(|id| {
        executor
            .load_run_record(id)
            .or_else(|| store.read_run_record(id).ok().map(|(r, _)| r))
            .is_some_and(|rec| sig.matches_run(&rec))
    })
}

fn infer_capsule_target(capsule: &CapsuleV1) -> String {
    if let Some(r) = capsule
        .test_runs
        .iter()
        .find(|r| is_failure_outcome(&r.outcome))
    {
        return format_test_id(r.class_name.as_deref(), &r.method_name);
    }
    if let Some(f) = capsule.failures.first() {
        if let Some(ref m) = f.method_name {
            return format_test_id(f.class_name.as_deref(), m);
        }
        if let Some(ref cls) = f.class_name {
            return cls.clone();
        }
        return f.task_path.clone();
    }
    capsule
        .tasks
        .iter()
        .find(|t| is_failure_outcome(&t.outcome))
        .map(|t| t.task_path.clone())
        .or_else(|| capsule.requested_tasks.first().cloned())
        .unwrap_or_else(|| ":test".to_string())
}

fn resolve_sketch_from_capsule(capsule: &CapsuleV1, cfg: &ReproConfig) -> Option<SyncSketchV1> {
    let raw_path = capsule
        .tier2_sketch_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let p = Path::new(raw_path);
    let candidates = if p.is_absolute() {
        vec![p.to_path_buf()]
    } else {
        let mut v = vec![cfg.project_dir.join(p)];
        if let Some(parent) = cfg.capsule_path.parent() {
            v.push(parent.join(p));
        }
        v
    };

    for candidate in candidates {
        if candidate.is_file() {
            if let Ok(sketch) = SyncSketchV1::read_from_file(&candidate) {
                return Some(sketch);
            }
        }
    }
    None
}

fn classify_perturbation_flake_kind(factor: Option<&FactorIntervention>) -> FlakeKind {
    let Some(f) = factor else {
        return FlakeKind::Schedule;
    };
    let name = f.name.to_ascii_lowercase();
    let kind = f.kind.to_ascii_lowercase();

    if kind == "environment"
        || name == "scrub_env"
        || name == "hermetic_fs"
        || name == "fail_on_unhermetic_fs"
        || name == "timezone"
        || name == "locale"
        || name == "virtual_cpus"
    {
        FlakeKind::Environment
    } else if name.contains("order")
        || name.contains("shuffle")
        || name == "listdir_shuffle"
        || name == "collection_shuffle"
        || name == "shuffle_classpath"
    {
        FlakeKind::Order
    } else if name.contains("clock")
        || name.contains("time")
        || name.contains("sleep")
        || name == "step_cost_ns"
    {
        FlakeKind::Time
    } else {
        FlakeKind::Schedule
    }
}

fn parse_file_and_line(loc: &str) -> Option<(String, u32)> {
    let trimmed = loc.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Check Java stack-frame parenthetical `pkg.Cls.method(File.java:42)` first.
    if let (Some(open), Some(close)) = (trimmed.rfind('('), trimmed.rfind(')')) {
        if open < close {
            let inner = &trimmed[open + 1..close];
            if let Some((file, line_str)) = inner.rsplit_once(':') {
                if let Ok(line) = line_str.trim().parse::<u32>() {
                    if !file.trim().is_empty() && line > 0 {
                        return Some((file.trim().to_string(), line));
                    }
                }
            }
        }
    }
    // Otherwise parse `path/to/File.ext:42` or `path/to/file.py:42:func`.
    let (file, tail) = trimmed.rsplit_once(':')?;
    if let Ok(line) = tail.trim().parse::<u32>() {
        if !file.trim().is_empty() && line > 0 {
            return Some((file.trim().to_string(), line));
        }
    }
    if let Some((py_file, line_str)) = file.rsplit_once(':') {
        if let Ok(line) = line_str.trim().parse::<u32>() {
            let py_trimmed = py_file.trim();
            if !py_trimmed.is_empty()
                && line > 0
                && (py_trimmed.ends_with(".py") || py_trimmed.contains('.'))
            {
                return Some((py_trimmed.to_string(), line));
            }
        }
    }
    None
}

fn parse_flipped_event_site(text: &str) -> Option<(Option<String>, String, u32)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    // `format_event_summary` output (what `FlippedOrder` holds): `<tid> <KIND> <op> at <loc>[ res=<r>][ (<detail>)]`.
    if let Some((head, after)) = trimmed.split_once(" at ") {
        let loc = after
            .split_once(" res=")
            .or_else(|| after.split_once(" ("))
            .map_or(after, |(loc, _)| loc);
        if let (Some(tid), Some((file, line))) = (
            head.split_whitespace().next().filter(|_| head.contains(' ')),
            parse_file_and_line(loc),
        ) {
            return Some((Some(tid.to_string()), file, line));
        }
    }
    // Legacy `T0@File.java:42(op)` or `File.java:42` formats.
    let (thread, rest) = if let Some((tid, after)) = trimmed.split_once('@') {
        (Some(tid.trim().to_string()), after)
    } else {
        (None, trimmed)
    };
    let loc_part = rest.split('(').next().unwrap_or(rest).trim();
    let (file, line) = parse_file_and_line(loc_part)?;
    Some((thread, file, line))
}

fn is_framework_stack_frame(frame: &str) -> bool {
    let trimmed = frame.trim().trim_start_matches("at ").trim();
    const JVM_PREFIXES: &[&str] = &[
        "java.",
        "javax.",
        "sun.",
        "jdk.",
        "org.junit.",
        "org.gradle.",
        "worker.org.gradle.",
        "org.opentest4j.",
    ];
    if JVM_PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
        return true;
    }

    let normalized = trimmed.replace('\\', "/").to_ascii_lowercase();
    const PY_MARKERS: &[&str] = &[
        "_pytest/",
        "/pytest/",
        "pluggy/",
        "site-packages/",
        "dist-packages/",
        "rewindpy/",
        "<frozen ",
        "/lib/python",
        "importlib",
        "runpy.py",
        "unittest/case.py",
        "unittest/suite.py",
        "unittest/runner.py",
    ];
    normalized.starts_with("pytest/") || PY_MARKERS.iter().any(|m| normalized.contains(m))
}

fn collect_conflicting_resource_events(events: &[CanonicalEvent]) -> BTreeMap<String, Vec<&CanonicalEvent>> {
    let mut by_res_tids: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    let mut by_res_writers: BTreeSet<String> = BTreeSet::new();
    let mut by_res_events: BTreeMap<String, Vec<&CanonicalEvent>> = BTreeMap::new();

    for ev in events {
        let is_access = matches!(
            ev.kind,
            EventKind::MemRead
                | EventKind::MemWrite
                | EventKind::SyncTry
                | EventKind::SyncAcquire
                | EventKind::SyncBlock
                | EventKind::SyncRelease
        );
        if !is_access || ev.res.is_empty() || ev.tid.is_empty() {
            continue;
        }
        by_res_tids.entry(ev.res.clone()).or_default().insert(&ev.tid);
        if matches!(
            ev.kind,
            EventKind::MemWrite | EventKind::SyncAcquire | EventKind::SyncRelease
        ) {
            by_res_writers.insert(ev.res.clone());
        }
        by_res_events.entry(ev.res.clone()).or_default().push(ev);
    }

    by_res_events.retain(|res, _| {
        by_res_tids.get(res).is_some_and(|tids| tids.len() >= 2)
            && by_res_writers.contains(res)
    });
    by_res_events
}

fn merge_proven_ranges(mut raw: Vec<CulpritRange>) -> Vec<CulpritRange> {
    raw.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.thread.cmp(&b.thread))
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.end_line.cmp(&b.end_line))
    });

    let mut merged: Vec<CulpritRange> = Vec::new();
    for item in raw {
        if let Some(last) = merged.last_mut() {
            if last.file == item.file
                && last.thread == item.thread
                && last.resource == item.resource
                && item.start_line <= last.end_line.saturating_add(16)
            {
                last.start_line = last.start_line.min(item.start_line);
                last.end_line = last.end_line.max(item.end_line);
                if last.step.is_none() {
                    last.step = item.step;
                }
                continue;
            }
        }
        merged.push(item);
    }
    merged
}

fn compute_culprit_ranges(
    capsule: &CapsuleV1,
    sketch: Option<&SyncSketchV1>,
    proof: Option<&CausalProof>,
    failing_events: &[CanonicalEvent],
    has_expected_signature: bool,
) -> Vec<CulpritRange> {
    let signature_allows_proven = |p: &CausalProof| -> bool {
        match p.signature_matched {
            Some(true) => true,
            Some(false) => false,
            None => !has_expected_signature,
        }
    };
    let mut proven_raw: Vec<CulpritRange> = Vec::new();
    let mut demoted_proof_sites: Vec<(String, u32, Option<String>, usize, String, Option<String>, Option<u64>, String)> =
        Vec::new();
    let conflicts_by_res = collect_conflicting_resource_events(failing_events);
    // Resources the proof points at. Conflicting accesses there are only ranked higher (role
    // `related_conflict`); the proof witnessed the pivot decision and the flipped pair, nothing more.
    let mut related_res: BTreeSet<String> = BTreeSet::new();

    // `proven` is reserved for what the proof witnessed: the pivot decision sites and the two events of its
    // flipped order, AND only when the proof's failure matches the capsule's expected signature.
    // A proven verdict without a pivot (e.g. PROVEN_DETERMINISTIC) witnessed no source site.
    if let Some((p, pv)) = proof
        .filter(|p| p.verdict.is_proven())
        .and_then(|p| p.pivot.as_ref().map(|pv| (p, pv)))
    {
        let allow_proven = signature_allows_proven(p);
        let flipped = p.flipped_order.as_ref();
        let proven_res = flipped
            .map(|f| f.shared_resource.as_str())
            .filter(|s| !s.is_empty());
        for (role, tid, loc, op, who) in [
            ("pivot_pass", &pv.pass_tid, &pv.pass_loc, &pv.pass_op, "Passing"),
            ("pivot_fail", &pv.fail_tid, &pv.fail_loc, &pv.fail_op, "Failing"),
        ] {
            if let Some((file, line)) = parse_file_and_line(loc) {
                let detail = format!("{who} twin chose {tid} at step {} ({op})", pv.step);
                let thread = (!tid.is_empty()).then(|| tid.clone());
                let resource = proven_res.map(str::to_string);
                if allow_proven {
                    proven_raw.push(CulpritRange {
                        file,
                        start_line: line,
                        end_line: line,
                        thread,
                        role: role.to_string(),
                        resource,
                        step: Some(pv.step),
                        proven: true,
                        label: "proven".to_string(),
                        rank: None,
                        detail,
                    });
                } else {
                    demoted_proof_sites.push((
                        file,
                        line,
                        thread,
                        95,
                        role.to_string(),
                        resource,
                        Some(pv.step),
                        format!("{detail} (demoted: proof failure did not confirm expected signature)"),
                    ));
                }
            }
        }
        if let Some(flipped) = flipped {
            for (role, txt) in [
                ("flipped_first", &flipped.first_event),
                ("flipped_second", &flipped.second_event),
            ] {
                if let Some((thread, file, line)) = parse_flipped_event_site(txt) {
                    let detail = format!("Inverted ordering on '{}' ({txt})", flipped.shared_resource);
                    let resource = proven_res.map(str::to_string);
                    if allow_proven {
                        proven_raw.push(CulpritRange {
                            file,
                            start_line: line,
                            end_line: line,
                            thread,
                            role: role.to_string(),
                            resource,
                            step: Some(pv.step),
                            proven: true,
                            label: "proven".to_string(),
                            rank: None,
                            detail,
                        });
                    } else {
                        demoted_proof_sites.push((
                            file,
                            line,
                            thread,
                            92,
                            role.to_string(),
                            resource,
                            Some(pv.step),
                            format!("{detail} (demoted: proof failure did not confirm expected signature)"),
                        ));
                    }
                }
            }
        }
        match proven_res {
            Some(res) => {
                related_res.insert(res.to_string());
            }
            None => {
                for (res, ev_list) in &conflicts_by_res {
                    if ev_list.iter().any(|ev| ev.step.abs_diff(pv.step) <= 8) {
                        related_res.insert(res.clone());
                    }
                }
            }
        }
    }

    let proven_ranges = merge_proven_ranges(proven_raw);

    let is_covered_by_proven = |file: &str, line: u32, thread: Option<&str>| -> bool {
        proven_ranges.iter().any(|pr| {
            pr.file == file
                && line >= pr.start_line
                && line <= pr.end_line
                && (thread.is_none() || pr.thread.as_deref() == thread)
        })
    };

    // Collect unproven candidate ranges keyed by (file, line, thread) with best priority score.
    #[derive(Clone)]
    struct CandidateInfo {
        score: usize,
        role: String,
        resource: Option<String>,
        step: Option<u64>,
        detail: String,
    }
    let mut candidates_map: BTreeMap<(String, u32, Option<String>), CandidateInfo> = BTreeMap::new();

    let mut insert_candidate = |file: String,
                                line: u32,
                                thread: Option<String>,
                                score: usize,
                                role: String,
                                resource: Option<String>,
                                step: Option<u64>,
                                detail: String| {
        if is_covered_by_proven(&file, line, thread.as_deref()) {
            return;
        }
        let key = (file, line, thread);
        match candidates_map.get_mut(&key) {
            Some(existing) if existing.score >= score => {}
            Some(existing) => {
                *existing = CandidateInfo {
                    score,
                    role,
                    resource,
                    step,
                    detail,
                };
            }
            None => {
                candidates_map.insert(
                    key,
                    CandidateInfo {
                        score,
                        role,
                        resource,
                        step,
                        detail,
                    },
                );
            }
        }
    };

    for (file, line, thread, score, role, resource, step, detail) in demoted_proof_sites {
        insert_candidate(file, line, thread, score, role, resource, step, detail);
    }

    // 1. Unproved conflicting accesses in failing_events; those on a resource the proof points at rank first.
    for (res, ev_list) in &conflicts_by_res {
        let related = related_res.contains(res);
        for ev in ev_list {
            if let Some((file, line)) = parse_file_and_line(&ev.loc) {
                let base: usize = if ev.kind == EventKind::MemWrite { 90 } else { 80 };
                let score = base + usize::from(related) * 5;
                let (role, detail) = if related {
                    (
                        "related_conflict",
                        format!(
                            "Conflicting {} on '{}' by {} at step {} (related to the proof, not itself witnessed)",
                            ev.kind, res, ev.tid, ev.step
                        ),
                    )
                } else {
                    ("unproved_conflict", format!("Unproved conflicting {} on '{}'", ev.kind, res))
                };
                insert_candidate(
                    file,
                    line,
                    (!ev.tid.is_empty()).then(|| ev.tid.clone()),
                    score,
                    role.to_string(),
                    Some(res.clone()),
                    Some(ev.step),
                    detail,
                );
            }
        }
    }

    // 2. SyncSketchV1 events near failure_seq.
    if let Some(sk) = sketch {
        let anchor = sk.anchor_seq();
        for ev in sk.near_failure_events(64) {
            if let Some(loc) = ev.loc.as_deref() {
                if let Some((file, line)) = parse_file_and_line(loc) {
                    let dist = ev.seq.abs_diff(anchor).min(64) as usize;
                    let score = 75usize.saturating_sub(dist / 2);
                    insert_candidate(
                        file,
                        line,
                        (!ev.tid.is_empty()).then(|| ev.tid.clone()),
                        score,
                        "sketch_sync".to_string(),
                        ev.resource.clone(),
                        Some(ev.seq),
                        format!("Tier 2 sketch {:?} near failureSeq {}", ev.kind, anchor),
                    );
                }
            }
        }
    }

    // 3. Sampled stacks from capsule failures and failed test runs.
    for tr in &capsule.test_runs {
        for (idx, frame) in tr.failure_stack.iter().enumerate() {
            if let Some((file, line)) = parse_file_and_line(frame) {
                let base: usize = if is_framework_stack_frame(frame) { 15 } else { 60 };
                let score = base.saturating_sub(idx.min(10));
                insert_candidate(
                    file,
                    line,
                    None,
                    score,
                    "stack_frame".to_string(),
                    None,
                    None,
                    format!("Capsule test failure stack: {}", frame.trim()),
                );
            }
        }
    }
    for f in &capsule.failures {
        if let Some(ref summary) = f.summary {
            for (idx, line_txt) in summary.lines().enumerate() {
                if let Some((file, line)) = parse_file_and_line(line_txt) {
                    let base: usize = if is_framework_stack_frame(line_txt) { 15 } else { 55 };
                    let score = base.saturating_sub(idx.min(10));
                    insert_candidate(
                        file,
                        line,
                        None,
                        score,
                        "failure_summary_frame".to_string(),
                        None,
                        None,
                        format!("Capsule failure summary: {}", line_txt.trim()),
                    );
                }
            }
        }
    }

    let mut ranked_candidates: Vec<((String, u32, Option<String>), CandidateInfo)> =
        candidates_map.into_iter().collect();
    ranked_candidates.sort_by(|a, b| {
        b.1.score
            .cmp(&a.1.score)
            .then_with(|| a.0 .0.cmp(&b.0 .0))
            .then_with(|| a.0 .1.cmp(&b.0 .1))
            .then_with(|| a.0 .2.cmp(&b.0 .2))
    });

    let mut out = proven_ranges;
    for (idx, ((file, line, thread), info)) in ranked_candidates.into_iter().enumerate() {
        out.push(CulpritRange {
            file,
            start_line: line,
            end_line: line,
            thread,
            role: info.role,
            resource: info.resource,
            step: info.step,
            proven: false,
            label: "candidate".to_string(),
            rank: Some(idx + 1),
            detail: info.detail,
        });
    }
    out
}

fn build_next_commands(
    verdict: &ReproVerdict,
    target: &str,
    proj: &Path,
    failing_run_id: Option<&str>,
    proof: Option<&CausalProof>,
    signatures: &[LogSignatureMatch],
    order: &[String],
) -> Vec<String> {
    let proj_str = proj.display().to_string();
    let mut cmds: Vec<String> = Vec::new();
    let mut push_unique = |cmd: String| {
        if !cmds.contains(&cmd) {
            cmds.push(cmd);
        }
    };

    match verdict {
        ReproVerdict::FlakeProven {
            kind: FlakeKind::Schedule,
        } => {
            if let Some(rid) = failing_run_id {
                if let Some(step) = proof.and_then(|p| p.pivot.as_ref().map(|pv| pv.step)) {
                    push_unique(format!("rewind inspect where {rid} --step {step}"));
                } else {
                    push_unique(format!("rewind inspect where {rid}"));
                }
                push_unique(format!("rewind prove {rid}"));
            }
            push_unique(format!("rewind check --seeds 200 -- {target}"));
        }
        ReproVerdict::FlakeProven {
            kind: FlakeKind::Order,
        } => {
            let tests = if order.is_empty() {
                target.to_owned()
            } else {
                order.join(" ")
            };
            push_unique(format!("rewind bisect order --victim {target} -- {tests}"));
            push_unique(format!("rewind check --seeds 200 -- {target}"));
        }
        ReproVerdict::FlakeProven {
            kind: FlakeKind::Time,
        } => {
            if let Some(rid) = failing_run_id {
                push_unique(format!("rewind inspect where {rid}"));
            }
            push_unique(format!(
                "rewind check --clock-chaos --seeds 200 -- {target}"
            ));
        }
        ReproVerdict::FlakeProven {
            kind: FlakeKind::Environment,
        } => {
            push_unique(format!("rewind check --sweep-env -- {target}"));
            push_unique(format!("rewind build verify inputs --dir {proj_str}"));
        }
        ReproVerdict::DeterministicFailure => {
            if let Some(rid) = failing_run_id {
                push_unique(format!("rewind inspect where {rid}"));
            }
            push_unique(format!("rewind build diagnose --dir {proj_str}"));
        }
        ReproVerdict::FlakeSuspected { .. } => {
            if let Some(rid) = failing_run_id {
                push_unique(format!("rewind prove {rid}"));
                push_unique(format!("rewind inspect where {rid}"));
            } else {
                push_unique(format!("rewind inspect why-no-repro --target {target}"));
            }
            push_unique(format!("rewind check --seeds 200 -- {target}"));
        }
        ReproVerdict::Infrastructure { .. } => {
            for sig in signatures {
                for c in &sig.next_commands {
                    push_unique(c.clone());
                }
            }
            push_unique(format!("rewind build diagnose --dir {proj_str}"));
        }
        ReproVerdict::Inconclusive { .. } => {
            push_unique(format!("rewind inspect why-no-repro --target {target}"));
            push_unique(format!("rewind check --seeds 200 -- {target}"));
            push_unique(format!("rewind build diagnose --dir {proj_str}"));
        }
    }

    cmds
}

fn map_proof_to_verdict(proof: &CausalProof) -> ReproVerdict {
    let proven = matches!(
        proof.verdict,
        ProofVerdict::ProvenCausal
            | ProofVerdict::ProvenPerturbationCausal
            | ProofVerdict::ProvenInputCausal
            | ProofVerdict::ProvenBuildCausal
            | ProofVerdict::ProvenDeterministic
    );
    if proven && proof.signature_matched == Some(false) {
        return ReproVerdict::FlakeSuspected {
            reason: format!(
                "The proof ({}) explains a failure that does not match the capsule's expected signature, so it is not a proof of the capsule failure: {}",
                proof.verdict.as_str(),
                proof.explanation
            ),
        };
    }
    match proof.verdict {
        ProofVerdict::ProvenCausal => ReproVerdict::FlakeProven {
            kind: FlakeKind::Schedule,
        },
        ProofVerdict::ProvenPerturbationCausal => ReproVerdict::FlakeProven {
            kind: classify_perturbation_flake_kind(proof.factor.as_ref()),
        },
        ProofVerdict::ProvenInputCausal => ReproVerdict::FlakeProven {
            kind: FlakeKind::Environment,
        },
        ProofVerdict::ProvenBuildCausal => ReproVerdict::FlakeProven {
            kind: FlakeKind::Order,
        },
        ProofVerdict::ProvenDeterministic => ReproVerdict::DeterministicFailure,
        ProofVerdict::Inconclusive | ProofVerdict::Fixed => {
            if proof.cause_kind == "environment_failure" {
                ReproVerdict::Infrastructure {
                    signature_ids: vec!["environment_failure".to_string()],
                    summary: proof.explanation.clone(),
                }
            } else {
                ReproVerdict::FlakeSuspected {
                    reason: proof.explanation.clone(),
                }
            }
        }
    }
}

/// Execute the 6-stage capsule reproduction pipeline using the current machine's environment.
pub fn execute_repro(
    capsule: &CapsuleV1,
    cfg: &ReproConfig,
    executor: &dyn ReproExecutor,
) -> Result<ReproReport> {
    let local = LocalEnvSnapshot::detect_for_capsule(capsule);
    execute_repro_with_local_env(capsule, cfg, &local, true, executor)
}

/// Execute the 6-stage capsule reproduction pipeline against an explicit `LocalEnvSnapshot`
/// (supporting deterministic cross-machine tests).
pub fn execute_repro_with_local_env(
    capsule: &CapsuleV1,
    cfg: &ReproConfig,
    local_env: &LocalEnvSnapshot,
    check_local_classpath: bool,
    executor: &dyn ReproExecutor,
) -> Result<ReproReport> {
    let mut stages: Vec<ReproStageRecord> = Vec::new();
    let target = infer_capsule_target(capsule);
    let sketch = resolve_sketch_from_capsule(capsule, cfg);
    let effective_signature = match cfg.expected_signature.as_ref() {
        Some(sig) if !sig.is_empty() => Some(sig.clone()),
        Some(_) => None,
        None => extract_expected_signature_from_capsule(capsule),
    };

    // Stage 0: Compare capsule JDK, classpath hashes, OS, and CPU count against local environment.
    let env_cmp = compare_capsule_env_with_local(capsule, local_env, check_local_classpath);
    let env_mismatches = env_cmp.mismatches.clone();
    stages.push(ReproStageRecord {
        stage: 0,
        name: "environment_compare".to_string(),
        status: if env_mismatches.is_empty() {
            "ok".to_string()
        } else {
            "mismatch".to_string()
        },
        detail: if env_mismatches.is_empty() {
            format!(
                "Matched OS={}, JDK={}, CPUs={:?}, classpathEntries={}",
                env_cmp.local_os,
                env_cmp.local_jdk.as_deref().unwrap_or("unknown"),
                env_cmp.local_cpus,
                env_cmp.classpath_checked
            )
        } else {
            env_mismatches.join("; ")
        },
    });

    // Stage 1: Classify capsule-level failure signatures and detect non-test task failures.
    let raw_texts = collect_capsule_failure_texts(capsule);
    let text_refs: Vec<(&str, &str)> = raw_texts
        .iter()
        .map(|(src, txt)| (src.as_str(), txt.as_str()))
        .collect();
    let signatures = classify_failure_signatures(&text_refs, &cfg.project_dir);
    let infra_sigs: Vec<&LogSignatureMatch> = signatures
        .iter()
        .filter(|s| {
            s.category == SignatureCategory::Infra || is_environment_failure_signature(&s.id)
        })
        .collect();

    if !infra_sigs.is_empty() {
        let signature_ids: Vec<String> = infra_sigs.iter().map(|s| s.id.clone()).collect();
        let summary = infra_sigs
            .iter()
            .map(|s| format!("{}: {}", s.label, s.matched_text))
            .collect::<Vec<_>>()
            .join("; ");
        stages.push(ReproStageRecord {
            stage: 1,
            name: "capsule_signature_classify".to_string(),
            status: "infrastructure".to_string(),
            detail: summary.clone(),
        });
        let verdict = ReproVerdict::Infrastructure {
            signature_ids,
            summary,
        };
        let next_commands = build_next_commands(
            &verdict,
            &target,
            &cfg.project_dir,
            None,
            None,
            &signatures,
            &[],
        );
        return Ok(ReproReport {
            schema_version: REPRO_SCHEMA_VERSION.to_string(),
            verdict,
            target,
            capsule_path: cfg.capsule_path.clone(),
            env_mismatches,
            signatures,
            launch_plan: None,
            stages,
            uninstrumented_runs: Vec::new(),
            order_probe: None,
            guided_outcome: None,
            proof: None,
            failing_run_id: None,
            culprit_ranges: Vec::new(),
            next_commands,
            expected_signature: effective_signature,
            signature_matched_runs: 0,
            unmatched_failures: 0,
        });
    }

    if capsule.test_launches.is_empty() {
        let failed_tasks: Vec<String> = capsule
            .tasks
            .iter()
            .filter(|t| is_failure_outcome(&t.outcome))
            .map(|t| {
                format!(
                    "{} ({})",
                    t.task_path,
                    t.failure_summary.as_deref().unwrap_or("task failed")
                )
            })
            .collect();
        let reason = if failed_tasks.is_empty() {
            "Capsule contains no testLaunches to reconstruct an executable test command."
                .to_string()
        } else {
            format!(
                "Non-test task failure with no testLaunches recorded: {}",
                failed_tasks.join("; ")
            )
        };
        stages.push(ReproStageRecord {
            stage: 1,
            name: "capsule_signature_classify".to_string(),
            status: "inconclusive".to_string(),
            detail: reason.clone(),
        });
        let verdict = ReproVerdict::Inconclusive { reason };
        let mut next_commands = build_next_commands(
            &verdict,
            &target,
            &cfg.project_dir,
            None,
            None,
            &signatures,
            &[],
        );
        if capsule.tasks.len() > 1 {
            let bisect_cmd = format!("rewind bisect tasks --dir {}", cfg.project_dir.display());
            if !next_commands.contains(&bisect_cmd) {
                next_commands.push(bisect_cmd);
            }
        }
        return Ok(ReproReport {
            schema_version: REPRO_SCHEMA_VERSION.to_string(),
            verdict,
            target,
            capsule_path: cfg.capsule_path.clone(),
            env_mismatches,
            signatures,
            launch_plan: None,
            stages,
            uninstrumented_runs: Vec::new(),
            order_probe: None,
            guided_outcome: None,
            proof: None,
            failing_run_id: None,
            culprit_ranges: Vec::new(),
            next_commands,
            expected_signature: effective_signature,
            signature_matched_runs: 0,
            unmatched_failures: 0,
        });
    }

    let plan = match build_launch_plan_inner(capsule, &cfg.capsule_path) {
        Ok(plan) => plan,
        Err(reason) => {
            stages.push(ReproStageRecord {
                stage: 1,
                name: "capsule_signature_classify".to_string(),
                status: "inconclusive".to_string(),
                detail: reason.clone(),
            });
            let verdict = ReproVerdict::Inconclusive { reason };
            let next_commands = build_next_commands(
                &verdict,
                &target,
                &cfg.project_dir,
                None,
                None,
                &signatures,
                &[],
            );
            return Ok(ReproReport {
                schema_version: REPRO_SCHEMA_VERSION.to_string(),
                verdict,
                target,
                capsule_path: cfg.capsule_path.clone(),
                env_mismatches,
                signatures,
                launch_plan: None,
                stages,
                uninstrumented_runs: Vec::new(),
                order_probe: None,
                guided_outcome: None,
                proof: None,
                failing_run_id: None,
                culprit_ranges: Vec::new(),
                next_commands,
                expected_signature: effective_signature,
                signature_matched_runs: 0,
                unmatched_failures: 0,
            });
        }
    };

    stages.push(ReproStageRecord {
        stage: 1,
        name: "capsule_signature_classify".to_string(),
        status: "ok".to_string(),
        detail: format!("Matched {} non-infra signature(s)", signatures.len()),
    });
    let sig = effective_signature.as_ref().filter(|s| !s.is_empty());
    let victim = plan.target.clone();
    let mut report = ReproReport {
        schema_version: REPRO_SCHEMA_VERSION.to_string(),
        verdict: ReproVerdict::Inconclusive {
            reason: String::new(),
        },
        target: victim.clone(),
        capsule_path: cfg.capsule_path.clone(),
        env_mismatches: env_mismatches.clone(),
        signatures,
        launch_plan: Some(plan.clone()),
        stages,
        uninstrumented_runs: Vec::new(),
        order_probe: None,
        guided_outcome: None,
        proof: None,
        failing_run_id: None,
        culprit_ranges: Vec::new(),
        next_commands: Vec::new(),
        expected_signature: effective_signature.clone(),
        signature_matched_runs: 0,
        unmatched_failures: 0,
    };
    // Fill signature counts and next commands, then return the report.
    let finish = |mut report: ReproReport| -> Result<ReproReport> {
        let (matched, unmatched) = evaluate_signature_counts(
            report.expected_signature.as_ref(),
            &report.target,
            &report.uninstrumented_runs,
            report.order_probe.as_ref(),
            report.guided_outcome.as_ref(),
            report.proof.as_ref(),
            executor,
            &cfg.store_dir,
        );
        report.signature_matched_runs = matched;
        report.unmatched_failures = unmatched;
        let order = report
            .order_probe
            .as_ref()
            .map(|p| p.failing_order.clone())
            .filter(|o| !o.is_empty())
            .unwrap_or_else(|| plan.test_order.clone());
        let mut next = build_next_commands(
            &report.verdict,
            &report.target,
            &cfg.project_dir,
            report.failing_run_id.as_deref(),
            report.proof.as_ref(),
            &report.signatures,
            &order,
        );
        if let Some(op) = report.order_probe.as_ref() {
            let unconfirmed = (op.order_dependent && op.polluter.is_none())
                || (!op.order_dependent && op.shuffled_failures > 0 && op.isolated_passes > 0);
            if unconfirmed {
                let cmd = format!(
                    "rewind bisect order --victim {} -- {}",
                    report.target,
                    order.join(" ")
                );
                if !next.contains(&cmd) {
                    next.insert(0, cmd);
                }
            }
        }
        let incidental = report
            .guided_outcome
            .as_ref()
            .map(|g| g.incidental_failing_run_ids.clone())
            .unwrap_or_default();
        for id in &incidental {
            for cmd in [format!("rewind prove {id}"), format!("rewind inspect where {id}")] {
                if !next.contains(&cmd) {
                    next.push(cmd);
                }
            }
        }
        report.next_commands = next;
        Ok(report)
    };

    // Stage 2: Rerun exact test launch & test order `deterministic_reruns` times without instrumentation.
    // Only reruns with structured evidence that the victim was entered and failed count as failures.
    let reruns = if cfg.deterministic_reruns == 0 {
        3
    } else {
        cfg.deterministic_reruns
    };
    let mut uninstrumented_runs = Vec::with_capacity(reruns);
    for _ in 0..reruns {
        uninstrumented_runs.push(executor.run_uninstrumented(&plan)?);
    }
    let outcomes: Vec<VictimOutcome> = uninstrumented_runs
        .iter()
        .map(|r| classify_victim_outcome(r, &victim, sig))
        .collect();
    let cnt = |o: VictimOutcome| outcomes.iter().filter(|x| **x == o).count();
    let matching = cnt(VictimOutcome::FailedMatching);
    let unmatched = cnt(VictimOutcome::FailedUnmatched);
    let passes = cnt(VictimOutcome::Passed);
    let launch_errors = cnt(VictimOutcome::LaunchError);
    let timeouts = cnt(VictimOutcome::TimedOut);
    let not_entered = cnt(VictimOutcome::NotEntered);
    let no_evidence = cnt(VictimOutcome::Unknown);
    let counts = format!(
        "{victim}: {matching} matching failure(s), {unmatched} different failure(s), {passes} pass(es), {not_entered} not entered, {launch_errors} launch error(s), {timeouts} timeout(s), {no_evidence} without structured evidence"
    );
    let victim_str: &str = &victim;
    let incidental_failures: BTreeSet<String> = uninstrumented_runs
        .iter()
        .zip(&outcomes)
        .flat_map(|(r, o)| {
            r.failed_tests.iter().filter_map(move |f| {
                let victim_match = test_id_matches_victim(&f.test_id, victim_str)
                    && *o == VictimOutcome::FailedMatching
                    && failure_matches_expected_signature(f, r, sig);
                (!victim_match).then(|| {
                    let id = if f.test_id.is_empty() {
                        "<unattributed>"
                    } else {
                        f.test_id.as_str()
                    };
                    format!("{id}: {}", uninstrumented_failure_fingerprint(f))
                })
            })
        })
        .collect();
    let incidental_list = incidental_failures
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");

    // (a) No rerun entered the victim and at least one could not launch: infrastructure, never a
    // verdict about the product.
    if matching + unmatched + passes == 0 && launch_errors + timeouts + not_entered > 0 {
        let mut ids = Vec::new();
        if launch_errors > 0 {
            ids.push("rerun_launch_error".to_string());
        }
        if timeouts > 0 {
            ids.push("rerun_timeout".to_string());
        }
        if not_entered > 0 {
            ids.push("victim_not_entered".to_string());
        }
        let first = uninstrumented_runs
            .iter()
            .zip(&outcomes)
            .find(|(_, o)| **o != VictimOutcome::Unknown)
            .map(|(r, o)| {
                let reason = match o {
                    VictimOutcome::TimedOut => format!(
                        "rerun exceeded its wall-clock deadline after {}ms and was killed",
                        r.duration_ms
                    ),
                    VictimOutcome::NotEntered => {
                        let others = r
                            .failed_tests
                            .iter()
                            .map(uninstrumented_failure_fingerprint)
                            .collect::<Vec<_>>()
                            .join("; ");
                        format!(
                            "test runner started but {victim} did not run (tests finished: {}{})",
                            r.tests_executed.unwrap_or(0),
                            if others.is_empty() {
                                String::new()
                            } else {
                                format!("; other failures: {others}")
                            }
                        )
                    }
                    _ => r
                        .launch_error
                        .clone()
                        .unwrap_or_else(|| "no test was entered".to_string()),
                };
                let tail = stderr_tail(&r.stderr);
                if tail.is_empty() {
                    reason
                } else {
                    format!("{reason}; stderr tail: {tail}")
                }
            })
            .unwrap_or_default();
        let summary = format!(
            "{}/{reruns} uninstrumented reruns never entered {victim}: {first}",
            launch_errors + timeouts + not_entered
        );
        report.stages.push(ReproStageRecord {
            stage: 2,
            name: "deterministic_reruns".to_string(),
            status: "launch_error".to_string(),
            detail: format!("{summary} ({counts})"),
        });
        report.verdict = ReproVerdict::Infrastructure {
            signature_ids: ids,
            summary,
        };
        report.uninstrumented_runs = uninstrumented_runs;
        return finish(report);
    }

    let mut prior_isolated: Vec<UninstrumentedRunResult> = Vec::new();
    let victim_fingerprints: BTreeSet<String> = uninstrumented_runs
        .iter()
        .flat_map(|r| {
            if sig.is_some() {
                select_victim_failure(r, &victim, sig)
                    .into_iter()
                    .collect::<Vec<_>>()
            } else {
                victim_failures(r, &victim)
            }
        })
        .map(uninstrumented_failure_fingerprint)
        .collect();
    let mut victim_passed_alone = false;
    // (b) Every rerun failed the victim with the matching failure (and, without a signature to
    // compare against, with one identical failure fingerprint). Run one isolated check as an
    // order-dependence hint, but NEVER short-circuit to `DeterministicFailure`: a high-frequency
    // concurrency/perturbation flake can fail every uninstrumented rerun and still pass under
    // Stage 3 schedule/perturbation exploration.
    let all_matching_consistent =
        matching == reruns && (sig.is_some() || victim_fingerprints.len() <= 1);
    if all_matching_consistent {
        match resolve_victim_isolation(&victim, &plan.test_order, &uninstrumented_runs, sig) {
            VictimIsolationScope::Concrete {
                oracle_victim,
                isolated_order,
            }
            | VictimIsolationScope::WholeClass {
                oracle_victim,
                isolated_order,
            } if plan.test_order.len() > isolated_order.len() => {
                let mut isolated = plan.clone();
                isolated.test_order = isolated_order;
                let iso = executor.run_uninstrumented(&isolated)?;
                victim_passed_alone =
                    classify_victim_outcome(&iso, &oracle_victim, sig) == VictimOutcome::Passed;
                prior_isolated.push(iso);
            }
            _ => {}
        }
    }
    let all_uninstrumented_failed = all_matching_consistent && !victim_passed_alone;

    // (c) Every rerun that ran the victim failed it with a different failure: the capsule failure
    // was not reproduced; the incidental failures are listed, never certified as the capsule's bug.
    if matching == 0 && passes == 0 && unmatched > 0 {
        let reason = format!(
            "Capsule failure not reproduced: {unmatched}/{reruns} uninstrumented rerun(s) failed {victim} with a different failure{}. Incidental failure(s): {incidental_list}",
            sig.map(|s| format!(" than the expected signature ({})", s.describe()))
                .unwrap_or_default()
        );
        report.stages.push(ReproStageRecord {
            stage: 2,
            name: "deterministic_reruns".to_string(),
            status: "different_failure".to_string(),
            detail: format!("{reason} ({counts})"),
        });
        report.verdict = ReproVerdict::Inconclusive { reason };
        report.culprit_ranges =
            compute_culprit_ranges(capsule, sketch.as_ref(), None, &[], sig.is_some());
        report.uninstrumented_runs = uninstrumented_runs;
        return finish(report);
    }

    let partial_uninstrumented_failure = matching > 0 && matching < reruns;
    let stage2_status = if all_uninstrumented_failed {
        "all_failed"
    } else if matching == reruns {
        if victim_passed_alone {
            "order_hint"
        } else {
            "differing_failures"
        }
    } else if partial_uninstrumented_failure {
        "intermittent"
    } else if passes == reruns {
        "all_passed"
    } else {
        "not_reproduced"
    };
    let stage2_detail = if all_uninstrumented_failed {
        let fp = victim_fingerprints.iter().next().cloned().unwrap_or_default();
        let alone = if prior_isolated.is_empty() {
            String::new()
        } else {
            "; the victim alone did not pass either".to_string()
        };
        format!(
            "failed {matching}/{reruns} uninstrumented reruns with a matching failure of {victim} ({fp}){alone}; continuing to Stage 3 schedule/perturbation exploration before ruling out flakiness ({counts})"
        )
    } else {
        format!(
            "{matching}/{reruns} uninstrumented reruns failed with a matching failure ({counts}){}",
            if incidental_list.is_empty() {
                String::new()
            } else {
                format!("; incidental: {incidental_list}")
            }
        )
    };
    report.stages.push(ReproStageRecord {
        stage: 2,
        name: "deterministic_reruns".to_string(),
        status: stage2_status.to_string(),
        detail: stage2_detail,
    });

    // Stage 3: measured order probes, then sketch-guided schedule exploration.
    let order_seeds = if cfg.order_seeds == 0 { 3 } else { cfg.order_seeds };
    let order_probe = measure_order_dependence(
        executor,
        &plan,
        sig,
        &uninstrumented_runs,
        &prior_isolated,
        order_seeds,
    )?;
    report.uninstrumented_runs = uninstrumented_runs;
    let order_suspected = !order_probe.order_dependent
        && order_probe.shuffled_failures > 0
        && order_probe.isolated_passes > 0;
    if order_probe.order_dependent {
        report.stages.push(ReproStageRecord {
            stage: 3,
            name: "order_and_guided_search".to_string(),
            status: "order_dependent".to_string(),
            detail: order_probe.detail.clone(),
        });
        report.verdict = ReproVerdict::FlakeProven {
            kind: FlakeKind::Order,
        };
        report.culprit_ranges =
            compute_culprit_ranges(capsule, sketch.as_ref(), None, &[], sig.is_some());
        report.order_probe = Some(order_probe);
        return finish(report);
    }
    report.stages.push(ReproStageRecord {
        stage: 3,
        name: "order_probe".to_string(),
        status: if order_suspected {
            "order_suspected"
        } else if order_probe.runs.is_empty() {
            "skipped"
        } else {
            "not_order_dependent"
        }
        .to_string(),
        detail: order_probe.detail.clone(),
    });
    let order_note = if order_suspected {
        format!(" Order suspected but not proven: {}", order_probe.detail)
    } else {
        String::new()
    };
    report.order_probe = Some(order_probe);

    let seeds = if cfg.seeds == 0 { 200 } else { cfg.seeds };
    let guided_outcome =
        executor.run_guided_check(&plan, sketch.as_ref(), seeds, cfg.jobs)?;
    let guided_passed_runs = guided_outcome
        .passed
        .max(guided_outcome.outcome_breakdown.target_pass);
    let guided_saw_pass = guided_passed_runs > 0;

    if guided_outcome.failed == 0 || guided_outcome.failing_run_ids.is_empty() {
        report.stages.push(ReproStageRecord {
            stage: 3,
            name: "order_and_guided_search".to_string(),
            status: "not_reproduced".to_string(),
            detail: format!(
                "Executed {} schedule(s) (valid={}) without target failure",
                guided_outcome.total_schedules,
                guided_outcome.outcome_breakdown.valid_runs()
            ),
        });
        let env_suffix = if env_mismatches.is_empty() {
            String::new()
        } else {
            format!(" Environment mismatches: {}", env_mismatches.join("; "))
        };
        report.verdict = if matching > 0 && guided_saw_pass {
            ReproVerdict::FlakeSuspected {
                reason: format!(
                    "Uninstrumented reruns failed with a matching failure {matching}/{reruns} times, while instrumented schedule/perturbation variation produced {guided_passed_runs} passing run(s) across {seeds} schedule(s) without reproducing the failure.{order_note}{env_suffix}"
                ),
            }
        } else if partial_uninstrumented_failure || order_suspected {
            ReproVerdict::FlakeSuspected {
                reason: format!(
                    "Uninstrumented reruns failed with a matching failure {matching}/{reruns} times, but {seeds} instrumented schedule(s) did not reproduce the failure.{order_note}{env_suffix}"
                ),
            }
        } else if all_uninstrumented_failed {
            ReproVerdict::Inconclusive {
                reason: format!(
                    "Uninstrumented reruns failed with a matching failure {matching}/{reruns} times, but Stage 3 executed {} guided schedule(s) with 0 passing and 0 failing target runs (valid={}), so determinism vs. flakiness could not be confirmed.{order_note}{env_suffix}",
                    guided_outcome.total_schedules,
                    guided_outcome.outcome_breakdown.valid_runs()
                ),
            }
        } else {
            ReproVerdict::Inconclusive {
                reason: format!(
                    "Failure did not reproduce across {reruns} uninstrumented rerun(s) ({counts}), the order probe, or {} guided schedule(s).{env_suffix}",
                    guided_outcome.total_schedules
                ),
            }
        };
        report.culprit_ranges =
            compute_culprit_ranges(capsule, sketch.as_ref(), None, &[], sig.is_some());
        report.guided_outcome = Some(guided_outcome);
        return finish(report);
    }

    // Split guided failures before Stage 4: only a failure matching the capsule's signature may be
    // proved as the capsule's flake; the others are incidental findings.
    let mut guided_outcome = guided_outcome;
    let (matching_ids, incidental_ids) =
        split_guided_failures(&guided_outcome, sig, executor, &cfg.store_dir);
    guided_outcome.incidental_failing_run_ids = incidental_ids;
    let incidental_count = guided_outcome.incidental_failing_run_ids.len();
    let Some(failing_run_id) = matching_ids.first().cloned() else {
        let reason = format!(
            "Capsule failure not reproduced: {incidental_count} guided failure(s) did not match the expected signature ({}). Incidental failing run(s), separate findings: {}",
            sig.map(|s| s.describe()).unwrap_or_default(),
            guided_outcome.incidental_failing_run_ids.join(", ")
        );
        report.stages.push(ReproStageRecord {
            stage: 3,
            name: "order_and_guided_search".to_string(),
            status: "incidental_only".to_string(),
            detail: reason.clone(),
        });
        report.verdict = if (matching > 0 && guided_saw_pass)
            || partial_uninstrumented_failure
            || order_suspected
        {
            ReproVerdict::FlakeSuspected {
                reason: format!(
                    "Uninstrumented reruns failed with a matching failure {matching}/{reruns} times while Stage 3 observed {guided_passed_runs} passing schedule(s) without reproducing the capsule failure; {reason}"
                ),
            }
        } else {
            ReproVerdict::Inconclusive { reason }
        };
        report.culprit_ranges =
            compute_culprit_ranges(capsule, sketch.as_ref(), None, &[], sig.is_some());
        report.guided_outcome = Some(guided_outcome);
        return finish(report);
    };
    report.stages.push(ReproStageRecord {
        stage: 3,
        name: "order_and_guided_search".to_string(),
        status: "reproduced".to_string(),
        detail: format!(
            "Reproduced {} failure(s) out of {} schedule(s) ({} matching the capsule signature, {} incidental); primary failing_run_id={}",
            guided_outcome.failed,
            guided_outcome.total_schedules,
            matching_ids.len(),
            incidental_count,
            failing_run_id
        ),
    });

    // Stage 4: Run counterfactual causal proof on the failing run and map ProofVerdict.
    let proof = executor.run_prove(&plan, &failing_run_id)?;
    let mut verdict = map_proof_to_verdict(&proof);
    let mut stage4_detail = proof.explanation.clone();
    if (guided_saw_pass || passes > 0) && verdict == ReproVerdict::DeterministicFailure {
        let mut observed = Vec::new();
        if passes > 0 {
            observed.push(format!(
                "Stage 2 already observed {passes}/{reruns} passing uninstrumented victim rerun(s)"
            ));
        }
        if guided_saw_pass {
            observed.push(format!(
                "Stage 3 already observed {guided_passed_runs} passing victim run(s) under schedule/perturbation variation"
            ));
        }
        let reason = format!(
            "Stage 4 returned ProvenDeterministic on {failing_run_id}, but {}; downgrading from deterministic_failure to flake_suspected ({})",
            observed.join(" and "),
            proof.explanation
        );
        stage4_detail = reason.clone();
        verdict = ReproVerdict::FlakeSuspected { reason };
    }
    report.verdict = verdict;
    report.stages.push(ReproStageRecord {
        stage: 4,
        name: "causal_proof".to_string(),
        status: proof.verdict.as_str().to_string(),
        detail: stage4_detail,
    });

    // Stage 5: Compute proven culprit ranges + ranked unproven candidates.
    // Candidate conflicts come from the proof's own fail twin when it is loadable; otherwise from the guided
    // failing run (only ever as unproven candidates: `proven` comes from the proof's pivot/flipped order).
    let failing_events = proof
        .fail_twin
        .as_ref()
        .map(|ft| executor.load_run_events(&ft.run_id))
        .filter(|events| !events.is_empty())
        .unwrap_or_else(|| executor.load_run_events(&failing_run_id));
    let culprit_ranges = compute_culprit_ranges(
        capsule,
        sketch.as_ref(),
        Some(&proof),
        &failing_events,
        sig.is_some(),
    );
    report.stages.push(ReproStageRecord {
        stage: 5,
        name: "culprit_attribution".to_string(),
        status: "ok".to_string(),
        detail: format!(
            "Attributed {} culprit range(s) ({} proven, {} candidate)",
            culprit_ranges.len(),
            culprit_ranges.iter().filter(|c| c.proven).count(),
            culprit_ranges.iter().filter(|c| !c.proven).count()
        ),
    });
    report.culprit_ranges = culprit_ranges;
    report.guided_outcome = Some(guided_outcome);
    report.proof = Some(proof);
    report.failing_run_id = Some(failing_run_id);
    finish(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capsule::{
        CapsuleClasspathEntry, CapsuleExceptionEntry, CapsuleFailure, CapsuleHostInfo,
        CapsuleTaskRecord, CapsuleTestLaunch, CapsuleTestRun, SyncSketchEvent, SyncSketchEventKind,
        CAPSULE_SCHEMA_VERSION, SYNC_SKETCH_SCHEMA_VERSION,
    };
    use crate::prove::{
        FlippedOrder, ProofPivot, ProofVerification, TwinRunSummary, PROOF_SCHEMA_VERSION,
    };
    use crate::schema::RunStatus;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use tempfile::tempdir;

    fn sample_capsule(dir: &Path) -> (CapsuleV1, PathBuf) {
        let jar = dir.join("app.jar");
        fs::write(&jar, b"app-jar-bytes").unwrap();
        let jar_hash = crate::capsule::hash_classpath_entry(&jar).unwrap().unwrap();

        let cap = CapsuleV1 {
            schema_version: CAPSULE_SCHEMA_VERSION.to_string(),
            created_at: "2026-12-11T05:00:00Z".to_string(),
            profile_tier: Some("tier0".to_string()),
            requested_tasks: vec![":test".to_string()],
            build_outcome: Some("FAILED".to_string()),
            host: CapsuleHostInfo {
                os: "Mac OS X".to_string(),
                os_version: None,
                arch: Some("aarch64".to_string()),
                available_processors: Some(8),
                jvm_version: Some("17.0.5".to_string()),
                host_load_average: None,
            },
            git: None,
            tasks: vec![CapsuleTaskRecord {
                order: 0,
                task_path: ":test".to_string(),
                start_ms: 100,
                duration_ms: 500,
                outcome: "FAILED".to_string(),
                failure_summary: Some("There were failing tests".to_string()),
                exception_chain: vec![],
            }],
            test_launches: vec![CapsuleTestLaunch {
                task_path: ":test".to_string(),
                jdk_version: Some("17".to_string()),
                jdk_home: Some("/jdk/17".to_string()),
                executable: Some("/jdk/17/bin/java".to_string()),
                jvm_args: vec![
                    "-Xmx512m".to_string(),
                    "-Dapi.secret=sha256:00112233".to_string(),
                ],
                classpath: vec![CapsuleClasspathEntry {
                    path: jar.display().to_string(),
                    kind: Some("file".to_string()),
                    sha256: Some(jar_hash),
                    size_bytes: Some(13),
                }],
                system_properties: BTreeMap::from([
                    ("user.timezone".to_string(), "UTC".to_string()),
                    ("auth.token".to_string(), "sha256:deadbeef".to_string()),
                ]),
                env_vars: BTreeMap::from([("SECRET".to_string(), "sha256:abcd".to_string())]),
                working_dir: Some(dir.display().to_string()),
                max_parallel_forks: Some(1),
                fork_every: Some(0),
            }],
            test_runs: vec![
                CapsuleTestRun {
                    order: 0,
                    task_path: ":test".to_string(),
                    class_name: Some("com.example.AlphaTest".to_string()),
                    method_name: "testOk".to_string(),
                    display_name: "testOk()".to_string(),
                    outcome: "PASSED".to_string(),
                    start_ms: 120,
                    duration_ms: 10,
                    fork: Some("Gradle Test Executor 1".to_string()),
                    failure_message: None,
                    failure_stack: vec![],
                    exception_chain: vec![],
                },
                CapsuleTestRun {
                    order: 1,
                    task_path: ":test".to_string(),
                    class_name: Some("com.example.OtherForkTest".to_string()),
                    method_name: "testOtherFork".to_string(),
                    display_name: "testOtherFork()".to_string(),
                    outcome: "PASSED".to_string(),
                    start_ms: 125,
                    duration_ms: 5,
                    fork: Some("Gradle Test Executor 2".to_string()),
                    failure_message: None,
                    failure_stack: vec![],
                    exception_chain: vec![],
                },
                CapsuleTestRun {
                    order: 2,
                    task_path: ":test".to_string(),
                    class_name: Some("com.example.RaceTest".to_string()),
                    method_name: "testRace".to_string(),
                    display_name: "testRace()".to_string(),
                    outcome: "FAILED".to_string(),
                    start_ms: 130,
                    duration_ms: 25,
                    fork: Some("Gradle Test Executor 1".to_string()),
                    failure_message: Some("AssertionError: stale read".to_string()),
                    failure_stack: vec![
                        "com.example.RaceTest.testRace(RaceTest.java:88)".to_string(),
                        "org.junit.Assert.fail(Assert.java:10)".to_string(),
                    ],
                    exception_chain: vec![],
                },
                CapsuleTestRun {
                    order: 3,
                    task_path: ":test".to_string(),
                    class_name: Some("com.example.AfterTest".to_string()),
                    method_name: "testAfter".to_string(),
                    display_name: "testAfter()".to_string(),
                    outcome: "PASSED".to_string(),
                    start_ms: 160,
                    duration_ms: 5,
                    fork: Some("Gradle Test Executor 1".to_string()),
                    failure_message: None,
                    failure_stack: vec![],
                    exception_chain: vec![],
                },
            ],
            failures: vec![CapsuleFailure {
                kind: "test_failure".to_string(),
                task_path: ":test".to_string(),
                class_name: Some("com.example.RaceTest".to_string()),
                method_name: Some("testRace".to_string()),
                fork: Some("Gradle Test Executor 1".to_string()),
                summary: Some("AssertionError: stale read".to_string()),
                exception_chain: vec![],
            }],
            tier1_events_path: None,
            tier2_sketch_path: None,
            truncation: None,
        };

        let cap_path = dir.join("build/reports/rewind/capsule-v1.json");
        (cap, cap_path)
    }

    fn matching_local_env() -> LocalEnvSnapshot {
        LocalEnvSnapshot {
            os: "macos".to_string(),
            available_processors: Some(8),
            jdk_version: Some("17.0.5".to_string()),
            classpath_hashes: BTreeMap::new(),
        }
    }

    fn sample_proof(verdict: ProofVerdict, factor: Option<FactorIntervention>) -> CausalProof {
        CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict,
            cause_kind: "schedule".to_string(),
            common_prefix_steps: 2,
            minimal_diff_size: 1,
            pivot: Some(ProofPivot {
                step: 3,
                pass_tid: "T0".to_string(),
                pass_loc: "Counter.java:14".to_string(),
                pass_op: "write".to_string(),
                fail_tid: "T1".to_string(),
                fail_loc: "Counter.java:28".to_string(),
                fail_op: "read".to_string(),
            }),
            flipped_order: Some(FlippedOrder {
                first_event: "T1@Counter.java:28(read)".to_string(),
                second_event: "T0@Counter.java:14(write)".to_string(),
                shared_resource: "count".to_string(),
            }),
            minimal_events_diff: vec![],
            pass_twin: Some(TwinRunSummary {
                run_id: "pass-1".to_string(),
                event_hash: "h1".to_string(),
                status: RunStatus::Pass,
                steps: 5,
                failure: None,
            }),
            fail_twin: Some(TwinRunSummary {
                run_id: "fail-1".to_string(),
                event_hash: "h2".to_string(),
                status: RunStatus::Fail,
                steps: 5,
                failure: None,
            }),
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification {
                pass_replayed_identical: true,
                fail_replayed_identical: true,
                prefix_identical: true,
            },
            explanation: "Counterfactual proof".to_string(),
            original_run_id: Some("fail-1".to_string()),
            target: Some("com.example.RaceTest#testRace".to_string()),
            seed: Some(1),
            factor,
            build_evidence: None,
            probes_executed: 4,
            outcome_breakdown: OutcomeBreakdown::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        }
    }

    struct MockExecutor {
        uninstrumented: RefCell<VecDeque<UninstrumentedRunResult>>,
        guided: GuidedCheckOutcome,
        proof: Option<CausalProof>,
        events_by_run: BTreeMap<String, Vec<CanonicalEvent>>,
    }

    impl ReproExecutor for MockExecutor {
        fn run_uninstrumented(&self, _plan: &ReproLaunchPlan) -> Result<UninstrumentedRunResult> {
            Ok(self
                .uninstrumented
                .borrow_mut()
                .pop_front()
                .unwrap_or(UninstrumentedRunResult {
                    passed: true,
                    exit_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                    duration_ms: 10,
                    ..Default::default()
                }))
        }

        fn run_guided_check(
            &self,
            _plan: &ReproLaunchPlan,
            _sketch: Option<&SyncSketchV1>,
            _seeds: u64,
            _jobs: Option<usize>,
        ) -> Result<GuidedCheckOutcome> {
            Ok(self.guided.clone())
        }

        fn run_prove(&self, _plan: &ReproLaunchPlan, _failing_run_id: &str) -> Result<CausalProof> {
            self.proof
                .clone()
                .ok_or_else(|| anyhow::anyhow!("missing mock proof"))
        }

        fn load_run_events(&self, run_id: &str) -> Vec<CanonicalEvent> {
            self.events_by_run.get(run_id).cloned().unwrap_or_default()
        }
    }

    #[test]
    fn build_launch_plan_preserves_fork_test_order_and_strips_redacted_secrets() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let plan = build_launch_plan(&cap, &cap_path).unwrap();

        assert_eq!(plan.target, "com.example.RaceTest#testRace");
        // Only Fork 1 tests up to order 2 (excluding Fork 2 and post-failure order 3).
        assert_eq!(
            plan.test_order,
            vec![
                "com.example.AlphaTest#testOk",
                "com.example.RaceTest#testRace"
            ]
        );
        assert_eq!(plan.jvm_args, vec!["-Xmx512m"]);
        assert_eq!(plan.redacted_args_filtered, 1);
        assert_eq!(
            plan.system_properties,
            BTreeMap::from([("user.timezone".to_string(), "UTC".to_string())])
        );
        assert_eq!(plan.redacted_props_filtered, 1);
    }

    #[test]
    fn stage1_classifies_infrastructure_from_capsule_without_running_tests() {
        let dir = tempdir().unwrap();
        let (mut cap, cap_path) = sample_capsule(dir.path());
        cap.failures.push(CapsuleFailure {
            kind: "test_failure".to_string(),
            task_path: ":test".to_string(),
            class_name: Some("com.example.NetTest".to_string()),
            method_name: Some("testPort".to_string()),
            fork: None,
            summary: Some("java.net.BindException: Address already in use".to_string()),
            exception_chain: vec![CapsuleExceptionEntry {
                r#type: Some("java.net.BindException".to_string()),
                message: Some("Address already in use".to_string()),
            }],
        });

        let exec = MockExecutor {
            uninstrumented: RefCell::new(VecDeque::new()),
            guided: GuidedCheckOutcome::default(),
            proof: None,
            events_by_run: BTreeMap::new(),
        };
        let cfg = ReproConfig {
            project_dir: dir.path().to_path_buf(),
            capsule_path: cap_path,
            ..Default::default()
        };
        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();

        match report.verdict {
            ReproVerdict::Infrastructure {
                ref signature_ids, ..
            } => assert!(signature_ids.contains(&"bind_collision".to_string())),
            other => panic!("expected Infrastructure verdict, got {other:?}"),
        }
        assert!(report.uninstrumented_runs.is_empty());
        assert!(report.next_commands.iter().any(|c| c.contains("build diagnose")));
    }

    #[test]
    fn stage1_returns_inconclusive_for_non_test_task_failure_without_launches() {
        let dir = tempdir().unwrap();
        let (mut cap, cap_path) = sample_capsule(dir.path());
        cap.test_launches.clear();
        cap.test_runs.clear();
        cap.failures = vec![CapsuleFailure {
            kind: "task_failure".to_string(),
            task_path: ":compileJava".to_string(),
            class_name: None,
            method_name: None,
            fork: None,
            summary: Some("error: cannot find symbol".to_string()),
            exception_chain: vec![],
        }];
        cap.tasks = vec![
            CapsuleTaskRecord {
                order: 0,
                task_path: ":clean".to_string(),
                start_ms: 0,
                duration_ms: 10,
                outcome: "EXECUTED".to_string(),
                failure_summary: None,
                exception_chain: vec![],
            },
            CapsuleTaskRecord {
                order: 1,
                task_path: ":compileJava".to_string(),
                start_ms: 10,
                duration_ms: 50,
                outcome: "FAILED".to_string(),
                failure_summary: Some("error: cannot find symbol".to_string()),
                exception_chain: vec![],
            },
        ];

        let exec = MockExecutor {
            uninstrumented: RefCell::new(VecDeque::new()),
            guided: GuidedCheckOutcome::default(),
            proof: None,
            events_by_run: BTreeMap::new(),
        };
        let cfg = ReproConfig {
            project_dir: dir.path().to_path_buf(),
            capsule_path: cap_path,
            ..Default::default()
        };
        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), false, &exec).unwrap();

        assert!(matches!(report.verdict, ReproVerdict::Inconclusive { .. }));
        assert!(report
            .next_commands
            .iter()
            .any(|c| c.contains("bisect tasks")));
    }

    #[test]
    fn stage2_consistent_failures_emit_deterministic_failure() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        // Every launch, the victim alone included, fails with the capsule's failure.
        // Stage 2 must NOT short-circuit; Stage 3 (guided check) and Stage 4 (proof) confirm
        // DeterministicFailure with 0 passing schedules and a ProvenDeterministic proof.
        let mut exec = ScriptedExecutor::new(|order| victim_fail_run(order));
        exec.guided = GuidedCheckOutcome {
            total_schedules: 5,
            passed: 0,
            failed: 5,
            failing_run_ids: vec!["fail-det".to_string()],
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 0,
                target_failure: 5,
                ..Default::default()
            },
            incidental_failing_run_ids: vec![],
        };
        exec.records.insert(
            "fail-det".to_string(),
            guided_fail_record("fail-det", VICTIM_FAILURE),
        );
        let mut det_proof = sample_proof(ProofVerdict::ProvenDeterministic, None);
        det_proof.pivot = None;
        det_proof.flipped_order = None;
        det_proof.signature_matched = Some(true);
        exec.proof = Some(det_proof);

        let cfg = repro_cfg(dir.path(), cap_path.clone());
        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();

        assert_eq!(report.verdict, ReproVerdict::DeterministicFailure);
        assert_eq!(report.uninstrumented_runs.len(), 3);
        assert_eq!(*exec.guided_calls.borrow(), 1);
        assert_eq!(*exec.proved.borrow(), vec!["fail-det".to_string()]);
        assert!(report.order_probe.is_some());
        assert!(report.guided_outcome.is_some());
        assert!(report.proof.is_some());
        let stage2 = report.stages.iter().find(|s| s.stage == 2).unwrap();
        assert_eq!(stage2.status, "all_failed");
        assert!(
            stage2
                .detail
                .contains("failed 3/3 uninstrumented reruns with a matching failure"),
            "{}",
            stage2.detail
        );
        assert!(report
            .culprit_ranges
            .iter()
            .any(|c| c.file == "RaceTest.java" && c.start_line == 88 && !c.proven));

        // Same failures but the victim passes alone: only a hint, decided by the measured probe
        // (recorded order fails 5/5, alone passes 5/5, Fisher p=1/252 < 0.01, single predecessor => confirmed polluter).
        let exec = ScriptedExecutor::new(|order| {
            if order.len() > 1 {
                victim_fail_run(order)
            } else {
                victim_pass_run(order)
            }
        });
        let victim =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        assert_eq!(
            victim.verdict,
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Order
            }
        );
        let op = victim.order_probe.as_ref().unwrap();
        assert_eq!((op.shuffled_failures, op.isolated_passes), (5, 5));
        assert!(op.detail.contains("Fisher exact"), "{}", op.detail);
        assert_eq!(op.polluter.as_deref(), Some("com.example.AlphaTest#testOk"));
        assert!(victim.next_commands.iter().all(|c| !c.contains("--target")));
    }

    /// Capsule whose recorded fork order is `[AlphaTest, OtherForkTest, RaceTest(victim)]`.
    fn three_test_capsule(dir: &Path) -> (CapsuleV1, PathBuf) {
        let (mut cap, cap_path) = sample_capsule(dir);
        cap.test_runs[1].fork = Some("Gradle Test Executor 1".to_string());
        (cap, cap_path)
    }

    const A: &str = "com.example.AlphaTest#testOk";
    const B: &str = "com.example.OtherForkTest#testOtherFork";

    /// Victim fails iff one of `polluters` ran before it.
    fn polluted_by(polluters: &'static [&'static str]) -> impl Fn(&[String]) -> UninstrumentedRunResult {
        move |order: &[String]| {
            let vpos = order.iter().position(|t| t == VICTIM).unwrap();
            if order[..vpos].iter().any(|t| polluters.contains(&t.as_str())) {
                victim_fail_run(order)
            } else {
                victim_pass_run(order)
            }
        }
    }

    #[test]
    fn r03_polluter_is_confirmed_by_pair_and_complement_not_guessed() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = three_test_capsule(dir.path());
        let cfg = repro_cfg(dir.path(), cap_path);
        assert_eq!(
            build_launch_plan(&cap, &cfg.capsule_path).unwrap().test_order,
            vec![A, B, VICTIM]
        );

        // Only B pollutes V: the old adapter named the first non-target test (A).
        const ONLY_B: &[&str] = &[B];
        const ONLY_A: &[&str] = &[A];
        for (polluters, expected) in [(ONLY_B, B), (ONLY_A, A)] {
            let exec = ScriptedExecutor::new(polluted_by(polluters));
            let report =
                execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec)
                    .unwrap();
            assert_eq!(
                report.verdict,
                ReproVerdict::FlakeProven {
                    kind: FlakeKind::Order
                },
                "{polluters:?}"
            );
            let op = report.order_probe.as_ref().unwrap();
            assert_eq!(op.polluter.as_deref(), Some(expected), "{}", op.detail);
            assert!(op.runs.iter().any(|r| r.purpose == "pair"
                && r.order == vec![expected.to_string(), VICTIM.to_string()]
                && r.victim_outcome == VictimOutcome::FailedMatching));
            assert!(op.runs.iter().any(|r| r.purpose == "complement"
                && r.victim_outcome == VictimOutcome::Passed));
            assert!(op.runs.iter().all(|r| r.victim_entered));
        }

        // Both A and B pollute: no single polluter can be confirmed => none, bisect-order pointer.
        let exec = ScriptedExecutor::new(polluted_by(&[A, B]));
        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        assert_eq!(
            report.verdict,
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Order
            }
        );
        let op = report.order_probe.as_ref().unwrap();
        assert_eq!(op.polluter, None, "{}", op.detail);
        assert!(op.detail.contains("polluter: none (unconfirmed"), "{}", op.detail);
        assert!(report.next_commands[0].starts_with("rewind bisect order --victim"));
    }

    #[test]
    fn r03_one_failure_in_order_is_not_order_proof() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = three_test_capsule(dir.path());
        let cfg = repro_cfg(dir.path(), cap_path);
        // Recorded order: fail, pass, pass, then passes; victim alone always passes.
        let n = std::rc::Rc::new(RefCell::new(0usize));
        let n2 = n.clone();
        let exec = ScriptedExecutor::new(move |order| {
            let mut k = n2.borrow_mut();
            *k += 1;
            if order.len() > 1 && *k == 1 {
                victim_fail_run(order)
            } else {
                victim_pass_run(order)
            }
        });
        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        assert!(
            matches!(report.verdict, ReproVerdict::FlakeSuspected { .. }),
            "{:?}",
            report.verdict
        );
        let op = report.order_probe.as_ref().unwrap();
        assert!(!op.order_dependent);
        assert_eq!(op.polluter, None);
        assert_eq!(op.shuffled_failures, 1);
        assert!(op.isolated_passes >= 2);
    }

    #[test]
    fn stage3_no_repro_reports_flake_suspected_on_partial_fail_or_inconclusive_with_env_mismatches()
    {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());

        // Partial uninstrumented failure + 0 guided failures -> FlakeSuspected
        let recorded = vec![A.to_string(), VICTIM.to_string()];
        let exec_partial = MockExecutor {
            uninstrumented: RefCell::new(VecDeque::from(vec![
                victim_fail_run(&recorded),
                victim_pass_run(&recorded),
            ])),
            guided: GuidedCheckOutcome {
                total_schedules: 20,
                passed: 20,
                failed: 0,
                failing_run_ids: vec![],
                outcome_breakdown: OutcomeBreakdown {
                    target_pass: 20,
                    ..Default::default()
                },
                incidental_failing_run_ids: vec![],
            },
            proof: None,
            events_by_run: BTreeMap::new(),
        };
        let cfg = ReproConfig {
            project_dir: dir.path().to_path_buf(),
            capsule_path: cap_path.clone(),
            deterministic_reruns: 2,
            seeds: 20,
            ..Default::default()
        };
        let report_suspected =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec_partial)
                .unwrap();
        assert!(matches!(
            report_suspected.verdict,
            ReproVerdict::FlakeSuspected { .. }
        ));

        // All uninstrumented pass + 0 guided failures + env mismatch -> Inconclusive listing env_mismatches
        let exec_none = MockExecutor {
            uninstrumented: RefCell::new(VecDeque::new()),
            guided: exec_partial.guided.clone(),
            proof: None,
            events_by_run: BTreeMap::new(),
        };
        let mismatched_env = LocalEnvSnapshot {
            os: "linux".to_string(),
            available_processors: Some(2),
            jdk_version: Some("21.0.1".to_string()),
            classpath_hashes: BTreeMap::new(),
        };
        let report_inc =
            execute_repro_with_local_env(&cap, &cfg, &mismatched_env, true, &exec_none).unwrap();
        assert!(!report_inc.env_mismatches.is_empty());
        match report_inc.verdict {
            ReproVerdict::Inconclusive { ref reason } => {
                assert!(reason.contains("osMismatch"));
                assert!(reason.contains("jdkMismatch"));
                assert!(reason.contains("cpuMismatch"));
            }
            other => panic!("expected Inconclusive, got {other:?}"),
        }
        assert!(report_inc
            .next_commands
            .iter()
            .any(|c| c.contains("inspect why-no-repro")));
    }

    #[test]
    fn stage4_and_stage5_map_all_proof_verdicts_and_compute_proven_and_candidate_ranges() {
        let dir = tempdir().unwrap();
        let (mut cap, cap_path) = sample_capsule(dir.path());
        let sketch_path = dir.path().join("sync-sketch-v1.json");
        let sketch = SyncSketchV1 {
            schema_version: SYNC_SKETCH_SCHEMA_VERSION.to_string(),
            target: Some("com.example.RaceTest#testRace".to_string()),
            failure_seq: Some(10),
            window_size: Some(20),
            dropped_events: 0,
            events: vec![SyncSketchEvent {
                seq: 8,
                logical_clock: 8,
                tid: "T2".to_string(),
                kind: SyncSketchEventKind::LockAcquire,
                resource: Some("auxLock".to_string()),
                loc: Some("Aux.java:55".to_string()),
                peer_tid: None,
                task_id: None,
                detail: None,
            }],
            edges: vec![],
        };
        fs::write(&sketch_path, serde_json::to_string(&sketch).unwrap()).unwrap();
        cap.tier2_sketch_path = Some("sync-sketch-v1.json".to_string());

        let events = vec![
            CanonicalEvent {
                step: 3,
                t: 30,
                tid: "T1".to_string(),
                kind: EventKind::MemRead,
                op: "read".to_string(),
                loc: "Counter.java:28".to_string(),
                res: "count".to_string(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 4,
                t: 40,
                tid: "T0".to_string(),
                kind: EventKind::MemWrite,
                op: "write".to_string(),
                loc: "Counter.java:16".to_string(),
                res: "count".to_string(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 5,
                t: 50,
                tid: "T0".to_string(),
                kind: EventKind::MemWrite,
                op: "write".to_string(),
                loc: "Cache.java:101".to_string(),
                res: "cacheMap".to_string(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 6,
                t: 60,
                tid: "T2".to_string(),
                kind: EventKind::MemRead,
                op: "read".to_string(),
                loc: "Cache.java:112".to_string(),
                res: "cacheMap".to_string(),
                detail: String::new(),
            },
        ];

        let exec = MockExecutor {
            uninstrumented: RefCell::new(VecDeque::new()),
            guided: GuidedCheckOutcome {
                total_schedules: 5,
                passed: 4,
                failed: 1,
                failing_run_ids: vec!["fail-1".to_string()],
                outcome_breakdown: OutcomeBreakdown {
                    target_pass: 4,
                    target_failure: 1,
                    ..Default::default()
                },
                incidental_failing_run_ids: vec![],
            },
            proof: Some(sample_proof(ProofVerdict::ProvenCausal, None)),
            events_by_run: BTreeMap::from([("fail-1".to_string(), events)]),
        };
        let cfg = ReproConfig {
            project_dir: dir.path().to_path_buf(),
            capsule_path: cap_path,
            deterministic_reruns: 1,
            seeds: 5,
            // An explicitly empty signature: no comparison, every guided failure is a candidate.
            expected_signature: Some(ExpectedSignature::default()),
            ..Default::default()
        };

        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        assert_eq!(
            report.verdict,
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Schedule
            }
        );
        assert_eq!(report.failing_run_id.as_deref(), Some("fail-1"));
        assert!(report
            .next_commands
            .iter()
            .any(|c| c == "rewind inspect where fail-1 --step 3"));
        assert!(report
            .next_commands
            .iter()
            .any(|c| c == "rewind prove fail-1"));

        let proven: Vec<&CulpritRange> =
            report.culprit_ranges.iter().filter(|c| c.proven).collect();
        let candidates: Vec<&CulpritRange> =
            report.culprit_ranges.iter().filter(|c| !c.proven).collect();
        assert!(!proven.is_empty());
        assert!(proven
            .iter()
            .all(|c| c.label == "proven" && c.rank.is_none()));
        assert!(proven
            .iter()
            .any(|c| c.file == "Counter.java" && c.start_line == 14 && c.end_line == 14 && c.thread.as_deref() == Some("T0")));
        // Counter.java:16 (T0 write on `count`) was never witnessed by the proof: a ranked related candidate.
        assert!(report.culprit_ranges.iter().any(|c| c.file == "Counter.java"
            && c.start_line == 16
            && c.thread.as_deref() == Some("T0")
            && c.role == "related_conflict"
            && !c.proven));
        assert!(proven
            .iter()
            .any(|c| c.file == "Counter.java" && c.start_line == 28 && c.thread.as_deref() == Some("T1")));

        assert!(!candidates.is_empty());
        assert!(candidates
            .iter()
            .all(|c| c.label == "candidate" && c.rank.is_some()));
        assert!(candidates.iter().any(|c| c.file == "Cache.java"));
        assert!(candidates.iter().any(|c| c.file == "Aux.java" && c.start_line == 55));
        assert!(candidates.iter().any(|c| c.file == "RaceTest.java" && c.start_line == 88));

        // Verify all ProofVerdict -> ReproVerdict mappings.
        let mut p_time = sample_proof(
            ProofVerdict::ProvenPerturbationCausal,
            Some(FactorIntervention {
                kind: "perturbation".to_string(),
                name: "clock_chaos".to_string(),
                pass_value: "false".to_string(),
                fail_value: "true".to_string(),
            }),
        );
        assert_eq!(
            map_proof_to_verdict(&p_time),
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Time
            }
        );
        p_time.factor = Some(FactorIntervention {
            kind: "perturbation".to_string(),
            name: "collection_shuffle".to_string(),
            pass_value: "false".to_string(),
            fail_value: "true".to_string(),
        });
        assert_eq!(
            map_proof_to_verdict(&p_time),
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Order
            }
        );
        p_time.factor = Some(FactorIntervention {
            kind: "environment".to_string(),
            name: "timezone".to_string(),
            pass_value: "UTC".to_string(),
            fail_value: "America/Los_Angeles".to_string(),
        });
        assert_eq!(
            map_proof_to_verdict(&p_time),
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Environment
            }
        );
        assert_eq!(
            map_proof_to_verdict(&sample_proof(ProofVerdict::ProvenInputCausal, None)),
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Environment
            }
        );
        assert_eq!(
            map_proof_to_verdict(&sample_proof(ProofVerdict::ProvenBuildCausal, None)),
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Order
            }
        );
        assert_eq!(
            map_proof_to_verdict(&sample_proof(ProofVerdict::ProvenDeterministic, None)),
            ReproVerdict::DeterministicFailure
        );
        assert!(matches!(
            map_proof_to_verdict(&sample_proof(ProofVerdict::Inconclusive, None)),
            ReproVerdict::FlakeSuspected { .. }
        ));
        let mut p_env_fail = sample_proof(ProofVerdict::Inconclusive, None);
        p_env_fail.cause_kind = "environment_failure".to_string();
        assert!(matches!(
            map_proof_to_verdict(&p_env_fail),
            ReproVerdict::Infrastructure { .. }
        ));
    }

    fn culprit_ev(step: u64, tid: &str, kind: EventKind, loc: &str, res: &str) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t: step * 10,
            tid: tid.to_string(),
            kind,
            op: if kind == EventKind::MemRead { "read" } else { "write" }.to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: String::new(),
        }
    }

    fn culprit_pivot_proof(flipped: Option<FlippedOrder>) -> CausalProof {
        let mut p = sample_proof(ProofVerdict::ProvenCausal, None);
        p.pivot = Some(ProofPivot {
            step: 3,
            pass_tid: "T0".to_string(),
            pass_loc: "Counter.java:14".to_string(),
            pass_op: "write".to_string(),
            fail_tid: "T1".to_string(),
            fail_loc: "Counter.java:100".to_string(),
            fail_op: "read".to_string(),
        });
        p.flipped_order = flipped;
        p
    }

    fn proven_roles(ranges: &[CulpritRange]) -> Vec<String> {
        let mut roles: Vec<String> = ranges.iter().filter(|c| c.proven).map(|c| c.role.clone()).collect();
        roles.sort();
        roles
    }

    /// F-PROOF-09 (A4:R05): of five conflicting accesses on the flipped resource only the flipped pair was
    /// witnessed; the other three stay ranked candidates.
    #[test]
    fn culprit_ranges_prove_only_pivot_and_flipped_pair() {
        let dir = tempdir().unwrap();
        let (cap, _) = sample_capsule(dir.path());
        let events = vec![
            culprit_ev(4, "T1", EventKind::MemRead, "Counter.java:200", "count"),
            culprit_ev(5, "T0", EventKind::MemWrite, "Counter.java:300", "count"),
            culprit_ev(6, "T0", EventKind::MemRead, "Counter.java:400", "count"),
            culprit_ev(7, "T1", EventKind::MemWrite, "Counter.java:500", "count"),
            culprit_ev(8, "T2", EventKind::MemWrite, "Counter.java:600", "count"),
        ];
        let proof = culprit_pivot_proof(Some(FlippedOrder {
            first_event: crate::events::format_event_summary(&events[0]),
            second_event: crate::events::format_event_summary(&events[1]),
            shared_resource: "count".to_string(),
        }));
        let ranges = compute_culprit_ranges(&cap, None, Some(&proof), &events, false);
        assert_eq!(
            proven_roles(&ranges),
            vec!["flipped_first", "flipped_second", "pivot_fail", "pivot_pass"],
            "ranges: {ranges:#?}"
        );
        for c in ranges.iter().filter(|c| c.proven) {
            assert_eq!(c.label, "proven");
        }
        let related: Vec<u32> = ranges
            .iter()
            .filter(|c| c.role == "related_conflict")
            .map(|c| c.start_line)
            .collect();
        assert_eq!(related.len(), 3, "ranges: {ranges:#?}");
        for line in [400, 500, 600] {
            assert!(related.contains(&line), "line {line} missing from {related:?}");
        }
        for c in ranges.iter().filter(|c| c.role == "related_conflict") {
            assert!(!c.proven && c.label == "candidate" && c.rank.is_some());
        }
    }

    /// F-PROOF-09: flipped-order sites parse both from `format_event_summary` output and the legacy form.
    #[test]
    fn culprit_ranges_parse_flipped_event_site_both_forms() {
        let ev = culprit_ev(4, "T1", EventKind::MemRead, "Counter.java:28", "count");
        let summary = crate::events::format_event_summary(&ev);
        assert_eq!(
            parse_flipped_event_site(&summary),
            Some((Some("T1".to_string()), "Counter.java".to_string(), 28)),
            "summary {summary:?}"
        );
        let mut jvm = culprit_ev(5, "T0", EventKind::MemWrite, "com.x.Counter.inc(Counter.java:14)", "count");
        jvm.detail = "v=3".to_string();
        assert_eq!(
            parse_flipped_event_site(&crate::events::format_event_summary(&jvm)),
            Some((Some("T0".to_string()), "Counter.java".to_string(), 14))
        );
        assert_eq!(
            parse_flipped_event_site("T1@Counter.java:28(read)"),
            Some((Some("T1".to_string()), "Counter.java".to_string(), 28))
        );
        assert_eq!(
            parse_flipped_event_site("Counter.java:9"),
            Some((None, "Counter.java".to_string(), 9))
        );
    }

    /// F-PROOF-09: a proven verdict without a pivot (deterministic proof) witnessed no source site.
    #[test]
    fn culprit_ranges_deterministic_proof_without_pivot_proves_nothing() {
        let dir = tempdir().unwrap();
        let (cap, _) = sample_capsule(dir.path());
        let mut proof = sample_proof(ProofVerdict::ProvenDeterministic, None);
        proof.pivot = None;
        proof.flipped_order = None;
        proof.fail_twin.as_mut().unwrap().failure =
            Some(serde_json::from_str(r#"{"kind":"assertion","message":"boom","step":5}"#).unwrap());
        let events = vec![
            culprit_ev(3, "T0", EventKind::MemWrite, "Counter.java:200", "count"),
            culprit_ev(4, "T1", EventKind::MemRead, "Counter.java:300", "count"),
            culprit_ev(40, "T0", EventKind::MemWrite, "Cache.java:10", "cacheMap"),
            culprit_ev(41, "T2", EventKind::MemRead, "Cache.java:90", "cacheMap"),
        ];
        let ranges = compute_culprit_ranges(&cap, None, Some(&proof), &events, false);
        assert!(proven_roles(&ranges).is_empty(), "ranges: {ranges:#?}");
        assert!(ranges.iter().any(|c| c.file == "Cache.java" && !c.proven));
    }

    /// F-PROOF-09: without a flipped order only the pivot decision sites are proven.
    #[test]
    fn culprit_ranges_without_flipped_order_prove_only_pivot_sites() {
        let dir = tempdir().unwrap();
        let (cap, _) = sample_capsule(dir.path());
        let proof = culprit_pivot_proof(None);
        let events = vec![
            culprit_ev(4, "T1", EventKind::MemRead, "Counter.java:200", "count"),
            culprit_ev(5, "T0", EventKind::MemWrite, "Counter.java:300", "count"),
            culprit_ev(30, "T0", EventKind::MemWrite, "Cache.java:10", "cacheMap"),
            culprit_ev(31, "T2", EventKind::MemRead, "Cache.java:90", "cacheMap"),
        ];
        let ranges = compute_culprit_ranges(&cap, None, Some(&proof), &events, false);
        assert_eq!(proven_roles(&ranges), vec!["pivot_fail", "pivot_pass"], "ranges: {ranges:#?}");
        assert!(ranges.iter().any(|c| c.file == "Counter.java" && c.start_line == 300 && !c.proven));
    }

    #[test]
    fn failure_outcome_matching_and_synthetic_suite_target_match_build_service_output() {
        let dir = tempdir().unwrap();
        let (mut cap, cap_path) = sample_capsule(dir.path());
        cap.test_runs[2].outcome = "FAILURE".to_string();
        cap.test_runs[2].failure_message =
            Some("java.net.BindException: Address already in use".to_string());
        cap.failures.clear();

        let plan = build_launch_plan(&cap, &cap_path).unwrap();
        assert_eq!(plan.target, "com.example.RaceTest#testRace");
        assert_eq!(infer_capsule_target(&cap), "com.example.RaceTest#testRace");

        let texts = collect_capsule_failure_texts(&cap);
        assert!(texts
            .iter()
            .any(|(src, txt)| src == "test:com.example.RaceTest#testRace"
                && txt.contains("BindException")));

        let exec = MockExecutor {
            uninstrumented: RefCell::new(VecDeque::new()),
            guided: GuidedCheckOutcome::default(),
            proof: None,
            events_by_run: BTreeMap::new(),
        };
        let cfg = ReproConfig {
            project_dir: dir.path().to_path_buf(),
            capsule_path: cap_path.clone(),
            ..Default::default()
        };
        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        assert_eq!(report.schema_version, REPRO_SCHEMA_VERSION);
        assert!(matches!(report.verdict, ReproVerdict::Infrastructure { .. }));

        // Synthetic suite errors map to class name rather than `cls#initializationError`.
        for synthetic in ["initializationError", "classMethod", "executionError"] {
            let mut syn_cap = cap.clone();
            syn_cap.test_runs[2].method_name = synthetic.to_string();
            let syn_plan = build_launch_plan(&syn_cap, &cap_path).unwrap();
            assert_eq!(syn_plan.target, "com.example.RaceTest");
        }
    }

    #[test]
    fn extract_expected_signature_from_capsule_extracts_exception_stack_and_message() {
        let dir = tempdir().unwrap();
        let (mut cap, _) = sample_capsule(dir.path());
        let sig = extract_expected_signature_from_capsule(&cap).expect("expected extracted signature");
        assert_eq!(sig.exception_type.as_deref(), Some("AssertionError"));
        assert_eq!(
            sig.stack_contains,
            vec!["com.example.RaceTest.testRace(RaceTest.java:88)".to_string()]
        );
        assert_eq!(sig.assertion_contains, vec!["stale read".to_string()]);

        // Empty capsule with no failures yields None.
        cap.test_runs.clear();
        cap.failures.clear();
        cap.tasks.clear();
        assert_eq!(extract_expected_signature_from_capsule(&cap), None);
    }

    #[test]
    fn repro_report_computes_signature_matched_and_unmatched_runs() {
        use crate::schema::{
            FailureInfo, PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
            DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
        };

        struct RecordAwareMockExecutor {
            inner: MockExecutor,
            records: BTreeMap<String, RunRecord>,
        }
        impl ReproExecutor for RecordAwareMockExecutor {
            fn run_uninstrumented(&self, plan: &ReproLaunchPlan) -> Result<UninstrumentedRunResult> {
                self.inner.run_uninstrumented(plan)
            }
            fn run_guided_check(
                &self,
                plan: &ReproLaunchPlan,
                sketch: Option<&SyncSketchV1>,
                seeds: u64,
                jobs: Option<usize>,
            ) -> Result<GuidedCheckOutcome> {
                self.inner.run_guided_check(plan, sketch, seeds, jobs)
            }
            fn run_prove(&self, plan: &ReproLaunchPlan, failing_run_id: &str) -> Result<CausalProof> {
                self.inner.run_prove(plan, failing_run_id)
            }
            fn load_run_events(&self, run_id: &str) -> Vec<CanonicalEvent> {
                self.inner.load_run_events(run_id)
            }
            fn load_run_record(&self, run_id: &str) -> Option<RunRecord> {
                self.records.get(run_id).cloned()
            }
        }

        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());

        let make_fail_rec = |run_id: &str, msg: &str| RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "17".to_string(),
            target: "com.example.RaceTest#testRace".to_string(),
            command: vec![],
            inputs_hash: "sha256:cap".to_string(),
            strategy: StrategyKind::Pct,
            seed: 1,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 5,
            virtual_time_ns: 100,
            event_count: 2,
            event_hash: "h".to_string(),
            failure: Some(FailureInfo {
                kind: "AssertionError".to_string(),
                message: msg.to_string(),
                step: Some(5),
                thread: Some("T1".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            started_at_utc: "2026-12-12T00:00:00Z".to_string(),
            duration_ms: 5,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: vec![],
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: Some(true),
            target_name: None,
            target_entry: Some(true),
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: Some(true),
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: PerturbationConfig::default(),
        };

        let mut records = BTreeMap::new();
        records.insert(
            "fail-match".to_string(),
            make_fail_rec(
                "fail-match",
                "AssertionError: stale read at com.example.RaceTest.testRace(RaceTest.java:88)",
            ),
        );
        records.insert(
            "fail-other".to_string(),
            make_fail_rec("fail-other", "NullPointerException: unrelated failure"),
        );

        let exec = RecordAwareMockExecutor {
            inner: MockExecutor {
                uninstrumented: RefCell::new(VecDeque::from(vec![
                    UninstrumentedRunResult {
                        passed: false,
                        exit_code: Some(1),
                        stdout: String::new(),
                        stderr: "AssertionError: stale read at com.example.RaceTest.testRace(RaceTest.java:88)".to_string(),
                        duration_ms: 10,
                        ..Default::default()
                    },
                    UninstrumentedRunResult {
                        passed: true,
                        exit_code: Some(0),
                        stdout: String::new(),
                        stderr: String::new(),
                        duration_ms: 10,
                        ..Default::default()
                    },
                ])),
                guided: GuidedCheckOutcome {
                    total_schedules: 5,
                    passed: 3,
                    failed: 2,
                    failing_run_ids: vec!["fail-match".to_string(), "fail-other".to_string()],
                    outcome_breakdown: OutcomeBreakdown {
                        target_pass: 3,
                        target_failure: 2,
                        ..Default::default()
                    },
                    incidental_failing_run_ids: vec![],
                },
                proof: Some(sample_proof(ProofVerdict::ProvenCausal, None)),
                events_by_run: BTreeMap::new(),
            },
            records,
        };

        let cfg = ReproConfig {
            project_dir: dir.path().to_path_buf(),
            capsule_path: cap_path,
            deterministic_reruns: 2,
            seeds: 5,
            ..Default::default()
        };

        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        assert!(report.expected_signature.is_some());
        // 1 uninstrumented match + 1 guided match = 2 matched; 1 guided mismatch = 1 unmatched.
        assert_eq!(report.signature_matched_runs, 2);
        assert_eq!(report.unmatched_failures, 1);

        // Verify backward-compatible JSON serialization / deserialization.
        let json = serde_json::to_string(&report).unwrap();
        let decoded: ReproReport = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.expected_signature, report.expected_signature);
        assert_eq!(decoded.signature_matched_runs, 2);
        assert_eq!(decoded.unmatched_failures, 1);
    }

    // ---- F-CORE-03 (A4:R02, R03, R04): evidence-gated verdicts --------------------------------

    /// Deterministic fake: the outcome of each uninstrumented launch is a pure function of the
    /// launched test order, so order probes are reproducible without sleeps or wall clocks.
    struct ScriptedExecutor {
        uninstrumented: Box<dyn Fn(&[String]) -> UninstrumentedRunResult>,
        launches: RefCell<Vec<Vec<String>>>,
        guided: GuidedCheckOutcome,
        guided_calls: RefCell<usize>,
        records: BTreeMap<String, RunRecord>,
        proof: Option<CausalProof>,
        proved: RefCell<Vec<String>>,
    }

    impl ScriptedExecutor {
        fn new(f: impl Fn(&[String]) -> UninstrumentedRunResult + 'static) -> Self {
            Self {
                uninstrumented: Box::new(f),
                launches: RefCell::new(Vec::new()),
                guided: GuidedCheckOutcome::default(),
                guided_calls: RefCell::new(0),
                records: BTreeMap::new(),
                proof: None,
                proved: RefCell::new(Vec::new()),
            }
        }
    }

    impl ReproExecutor for ScriptedExecutor {
        fn run_uninstrumented(&self, plan: &ReproLaunchPlan) -> Result<UninstrumentedRunResult> {
            let order = if plan.test_order.is_empty() {
                vec![plan.target.clone()]
            } else {
                plan.test_order.clone()
            };
            self.launches.borrow_mut().push(order.clone());
            Ok((self.uninstrumented)(&order))
        }
        fn run_guided_check(
            &self,
            _plan: &ReproLaunchPlan,
            _sketch: Option<&SyncSketchV1>,
            _seeds: u64,
            _jobs: Option<usize>,
        ) -> Result<GuidedCheckOutcome> {
            *self.guided_calls.borrow_mut() += 1;
            Ok(self.guided.clone())
        }
        fn run_prove(&self, _plan: &ReproLaunchPlan, failing_run_id: &str) -> Result<CausalProof> {
            self.proved.borrow_mut().push(failing_run_id.to_string());
            self.proof
                .clone()
                .ok_or_else(|| anyhow::anyhow!("missing scripted proof"))
        }
        fn load_run_events(&self, _run_id: &str) -> Vec<CanonicalEvent> {
            Vec::new()
        }
        fn load_run_record(&self, run_id: &str) -> Option<RunRecord> {
            self.records.get(run_id).cloned()
        }
    }

    const VICTIM: &str = "com.example.RaceTest#testRace";
    const VICTIM_FAILURE: &str =
        "java.lang.AssertionError: stale read\n\tat com.example.RaceTest.testRace(RaceTest.java:88)";

    /// The JVM never reached a test: missing main class / bad option / classpath problem.
    fn launch_error_run() -> UninstrumentedRunResult {
        UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            stderr: "Error: Could not find or load main class dev.rewind.agent.RewindRunner"
                .to_string(),
            duration_ms: 5,
            runner_started: Some(false),
            tests_executed: Some(0),
            launch_error: Some(
                "JVM exited (exit code 1) before the test runner started".to_string(),
            ),
            ..Default::default()
        }
    }

    /// Every test in `order` ran; the victim failed with the capsule's failure.
    fn victim_fail_run(order: &[String]) -> UninstrumentedRunResult {
        let mut r = victim_pass_run(order);
        r.passed = false;
        r.exit_code = Some(1);
        r.passed_tests.retain(|t| t != VICTIM);
        r.failed_tests.push(UninstrumentedTestFailure {
            test_id: VICTIM.to_string(),
            failure_class: Some("java.lang.AssertionError".to_string()),
            message: Some("stale read".to_string()),
            stack_excerpt: VICTIM_FAILURE.to_string(),
        });
        r.stderr = VICTIM_FAILURE.to_string();
        r
    }

    /// Every test in `order` ran and passed.
    fn victim_pass_run(order: &[String]) -> UninstrumentedRunResult {
        UninstrumentedRunResult {
            passed: true,
            exit_code: Some(0),
            duration_ms: 5,
            order: order.to_vec(),
            runner_started: Some(true),
            tests_executed: Some(order.len()),
            passed_tests: order.to_vec(),
            ..Default::default()
        }
    }

    fn exit_zero_run() -> UninstrumentedRunResult {
        victim_pass_run(&[VICTIM.to_string()])
    }

    #[test]
    fn r02_run_dir_evidence_parses_runner_events_and_worker_result() {
        let dir = tempdir().unwrap();
        let order = vec![A.to_string(), VICTIM.to_string()];
        // Recorded shape of `RewindRunner --junit` without an agent (REWIND_RUN_DIR set).
        fs::write(
            dir.path().join("events.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"session.start","loc":"","res":"","detail":"seed=0"}"#,
                format_args!(r#"{{"step":0,"t":0,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"","res":"{A}","detail":""}}"#),
                format_args!(r#"{{"step":0,"t":0,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"","res":"{VICTIM}","detail":"java.lang.AssertionError"}}"#),
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail", "exitCode": 1, "targetReached": true,
                "failureClass": "java.lang.AssertionError", "failureMessage": "stale read",
                "stackTrace": VICTIM_FAILURE,
            })
            .to_string(),
        )
        .unwrap();
        let mut r = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            ..Default::default()
        };
        apply_uninstrumented_run_dir_evidence(&mut r, dir.path(), &order);
        assert_eq!(r.runner_started, Some(true));
        assert_eq!(r.tests_executed, Some(2));
        assert_eq!(r.passed_tests, vec![A.to_string()]);
        assert_eq!(r.failed_tests.len(), 1);
        assert_eq!(r.failed_tests[0].test_id, VICTIM);
        assert_eq!(r.failed_tests[0].message.as_deref(), Some("stale read"));
        assert!(r.launch_error.is_none());
        let (cap, _) = sample_capsule(dir.path());
        let sig = extract_expected_signature_from_capsule(&cap).unwrap();
        assert_eq!(
            classify_victim_outcome(&r, VICTIM, Some(&sig)),
            VictimOutcome::FailedMatching
        );
        let other = ExpectedSignature::from_exprs(&["assert:cache is null".to_string()]);
        assert_eq!(
            classify_victim_outcome(&r, VICTIM, Some(&other)),
            VictimOutcome::FailedUnmatched
        );
        assert_eq!(classify_victim_outcome(&r, A, None), VictimOutcome::Passed);

        // Missing test class: setup blocker, target never reached => launch error.
        let cnf = tempdir().unwrap();
        fs::write(
            cnf.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail", "exitCode": 1, "targetReached": false,
                "failureClass": "java.lang.ClassNotFoundException", "failureMessage": "demo.NopeTest",
                "firstBlocker": {"phase": "setup", "exceptionType": "java.lang.ClassNotFoundException", "message": "demo.NopeTest"},
            })
            .to_string(),
        )
        .unwrap();
        let mut r = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            ..Default::default()
        };
        apply_uninstrumented_run_dir_evidence(&mut r, cnf.path(), &["demo.NopeTest#x".to_string()]);
        assert_eq!(
            r.launch_error.as_deref(),
            Some("test runner never entered a test during setup (java.lang.ClassNotFoundException: demo.NopeTest)")
        );
        assert_eq!(classify_victim_outcome(&r, "demo.NopeTest#x", None), VictimOutcome::LaunchError);

        // JVM never started (bad option): nothing written.
        let empty = tempdir().unwrap();
        let mut r = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            ..Default::default()
        };
        apply_uninstrumented_run_dir_evidence(&mut r, empty.path(), &order);
        assert_eq!(r.runner_started, Some(false));
        assert!(r.launch_error.as_deref().unwrap().contains("before the test runner started"));

        // Timed out: never a launch error, never a failure.
        let mut r = UninstrumentedRunResult {
            timed_out: true,
            ..Default::default()
        };
        apply_uninstrumented_run_dir_evidence(&mut r, empty.path(), &order);
        assert!(r.launch_error.is_none());
        assert_eq!(classify_victim_outcome(&r, VICTIM, None), VictimOutcome::TimedOut);

        // A non-assertion failure without ASSERTION_ENTRY is attributed by the test's stack frame.
        let npe = tempdir().unwrap();
        fs::write(
            npe.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail", "targetReached": true,
                "failureClass": "java.lang.NullPointerException", "failureMessage": "boom",
                "stackTrace": "java.lang.NullPointerException: boom\n\tat com.example.AlphaTest.testOk(AlphaTest.java:3)",
            })
            .to_string(),
        )
        .unwrap();
        let mut r = UninstrumentedRunResult::default();
        apply_uninstrumented_run_dir_evidence(&mut r, npe.path(), &order);
        assert_eq!(r.failed_tests[0].test_id, A);
        assert_eq!(classify_victim_outcome(&r, VICTIM, None), VictimOutcome::NotEntered);
    }

    #[test]
    fn r02_all_reruns_failing_a_different_test_or_failure_is_not_deterministic() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let exec = ScriptedExecutor::new(|order| {
            let mut r = victim_fail_run(order);
            r.failed_tests[0].message = Some("expected:<10> but was:<5>".to_string());
            r.failed_tests[0].stack_excerpt = String::new();
            r.stderr = String::new();
            r
        });
        let report = execute_repro_with_local_env(
            &cap,
            &repro_cfg(dir.path(), cap_path),
            &matching_local_env(),
            true,
            &exec,
        )
        .unwrap();
        match &report.verdict {
            ReproVerdict::Inconclusive { reason } => {
                assert!(reason.contains("Capsule failure not reproduced"), "{reason}");
                assert!(reason.contains("expected:<10> but was:<5>"), "{reason}");
            }
            other => panic!("expected Inconclusive, got {other:?}"),
        }
        assert_eq!(report.unmatched_failures, 3);
        assert_eq!(report.signature_matched_runs, 0);
    }

    fn repro_cfg(dir: &Path, cap_path: PathBuf) -> ReproConfig {
        ReproConfig {
            project_dir: dir.to_path_buf(),
            store_dir: dir.join("runs"),
            capsule_path: cap_path,
            deterministic_reruns: 3,
            seeds: 5,
            ..Default::default()
        }
    }

    fn guided_fail_record(run_id: &str, msg: &str) -> RunRecord {
        use crate::schema::{
            FailureInfo, PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
            DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
        };
        RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "17".to_string(),
            target: VICTIM.to_string(),
            command: vec![],
            inputs_hash: "sha256:cap".to_string(),
            strategy: StrategyKind::Guided,
            seed: 1,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 5,
            virtual_time_ns: 100,
            event_count: 2,
            event_hash: "h".to_string(),
            failure: Some(FailureInfo {
                kind: "exception".to_string(),
                message: msg.to_string(),
                step: Some(5),
                thread: Some("T1".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            started_at_utc: "2026-12-12T00:00:00Z".to_string(),
            duration_ms: 5,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: vec![],
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: Some(true),
            target_name: None,
            target_entry: Some(true),
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: Some(true),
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
    fn r02_launch_errors_on_every_rerun_are_infrastructure_not_deterministic_failure() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let exec = ScriptedExecutor::new(|_| launch_error_run());
        let report = execute_repro_with_local_env(
            &cap,
            &repro_cfg(dir.path(), cap_path),
            &matching_local_env(),
            true,
            &exec,
        )
        .unwrap();
        match &report.verdict {
            ReproVerdict::Infrastructure { summary, .. } => {
                assert!(summary.contains("never entered"), "{summary}");
                assert!(summary.contains("Could not find or load main class"), "{summary}");
            }
            other => panic!("launch errors must not certify a product bug, got {other:?}"),
        }
        assert!(report.next_commands.iter().all(|c| !c.contains("bisect order")));
    }

    #[test]
    fn r02_single_isolated_exit_zero_after_launch_errors_is_not_order_proof() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        // Recorded order [AlphaTest, RaceTest] never enters a test; the victim alone exits 0.
        let exec = ScriptedExecutor::new(|order| {
            if order.len() > 1 {
                launch_error_run()
            } else {
                exit_zero_run()
            }
        });
        let report = execute_repro_with_local_env(
            &cap,
            &repro_cfg(dir.path(), cap_path),
            &matching_local_env(),
            true,
            &exec,
        )
        .unwrap();
        assert!(
            !matches!(
                report.verdict,
                ReproVerdict::FlakeProven { .. } | ReproVerdict::DeterministicFailure
            ),
            "got {:?}",
            report.verdict
        );
        assert!(report.order_probe.as_ref().is_none_or(|p| !p.order_dependent));
    }

    #[test]
    fn r04_guided_failures_that_do_not_match_the_capsule_signature_are_not_proved() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let mut exec = ScriptedExecutor::new(|_| exit_zero_run());
        exec.guided = GuidedCheckOutcome {
            total_schedules: 5,
            passed: 4,
            failed: 1,
            failing_run_ids: vec!["fail-npe".to_string()],
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 4,
                target_failure: 1,
                ..Default::default()
            },
            incidental_failing_run_ids: vec![],
        };
        exec.records.insert(
            "fail-npe".to_string(),
            guided_fail_record("fail-npe", "java.lang.NullPointerException: cache is null"),
        );
        exec.proof = Some(sample_proof(ProofVerdict::ProvenCausal, None));
        let report = execute_repro_with_local_env(
            &cap,
            &repro_cfg(dir.path(), cap_path),
            &matching_local_env(),
            true,
            &exec,
        )
        .unwrap();
        assert!(exec.proved.borrow().is_empty(), "proved {:?}", exec.proved.borrow());
        match &report.verdict {
            ReproVerdict::Inconclusive { reason } => {
                assert!(reason.contains("not reproduced"), "{reason}");
                assert!(reason.contains("fail-npe"), "{reason}");
            }
            other => panic!("expected Inconclusive, got {other:?}"),
        }
        assert!(report.failing_run_id.is_none());
        assert_eq!(
            report.guided_outcome.as_ref().unwrap().incidental_failing_run_ids,
            vec!["fail-npe".to_string()]
        );
        assert!(report.next_commands.iter().any(|c| c == "rewind prove fail-npe"));
    }

    #[test]
    fn r04_proof_with_unmatched_signature_never_maps_to_flake_proven() {
        let mut proof = sample_proof(ProofVerdict::ProvenCausal, None);
        proof.signature_matched = Some(false);
        assert!(
            matches!(map_proof_to_verdict(&proof), ReproVerdict::FlakeSuspected { .. }),
            "got {:?}",
            map_proof_to_verdict(&proof)
        );
        proof.signature_matched = Some(true);
        assert_eq!(
            map_proof_to_verdict(&proof),
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Schedule
            }
        );
    }

    #[test]
    fn python_framework_frames_are_filtered_and_user_frames_normalized_in_signature_extraction() {
        let dir = tempdir().unwrap();
        let (mut cap, _) = sample_capsule(dir.path());
        cap.test_runs.clear();
        cap.failures.clear();
        cap.test_runs.push(CapsuleTestRun {
            class_name: Some("tests/test_race.py".to_string()),
            method_name: "test_counter".to_string(),
            outcome: "FAILURE".to_string(),
            order: 0,
            duration_ms: 10,
            failure_message: Some("AssertionError: counter lost update".to_string()),
            failure_stack: vec![
                "/home/runner/.venv/lib/python3.13/site-packages/_pytest/runner.py:341:pytest_runtest_call".to_string(),
                "/home/runner/.venv/lib/python3.13/site-packages/pluggy/_callers.py:167:_multicall".to_string(),
                "C:\\runner\\work\\app\\.venv\\site-packages\\rewindpy\\scheduler.py:88:step".to_string(),
                "/home/runner/work/app/tests/test_race.py:42:test_counter".to_string(),
                "C:\\runner\\work\\app\\src\\counter.py:19:increment".to_string(),
            ],
            exception_chain: vec![CapsuleExceptionEntry {
                r#type: Some("AssertionError".to_string()),
                message: Some("counter lost update".to_string()),
            }],
            ..Default::default()
        });

        let sig = extract_expected_signature_from_capsule(&cap).expect("expected Python signature");
        assert_eq!(sig.exception_type.as_deref(), Some("AssertionError"));
        assert_eq!(
            sig.stack_contains,
            vec![
                "test_race.py:42:test_counter".to_string(),
                "counter.py:19:increment".to_string(),
            ]
        );
        assert_eq!(sig.assertion_contains, vec!["counter lost update".to_string()]);
    }

    #[test]
    fn f11_proven_verdict_with_unmatched_or_missing_signature_match_demotes_culprits_to_candidate() {
        let dir = tempdir().unwrap();
        let (cap, _) = sample_capsule(dir.path());
        let events = vec![
            culprit_ev(4, "T1", EventKind::MemRead, "Counter.java:200", "count"),
            culprit_ev(5, "T0", EventKind::MemWrite, "Counter.java:300", "count"),
        ];
        let flipped = Some(FlippedOrder {
            first_event: crate::events::format_event_summary(&events[0]),
            second_event: crate::events::format_event_summary(&events[1]),
            shared_resource: "count".to_string(),
        });

        // 1. signature_matched == Some(false) must emit zero proven ranges and demote pivot/flipped to candidate.
        let mut proof_false = culprit_pivot_proof(flipped.clone());
        proof_false.signature_matched = Some(false);
        let ranges_false = compute_culprit_ranges(&cap, None, Some(&proof_false), &events, true);
        assert!(ranges_false.iter().all(|c| !c.proven && c.label == "candidate"), "ranges: {ranges_false:#?}");
        assert!(ranges_false.iter().any(|c| c.role == "pivot_pass" && c.label == "candidate"));
        assert!(ranges_false.iter().any(|c| c.role == "pivot_fail" && c.label == "candidate"));

        // 2. signature_matched == None when an expected signature is present must also demote to candidate.
        let mut proof_none = culprit_pivot_proof(flipped);
        proof_none.signature_matched = None;
        let ranges_none = compute_culprit_ranges(&cap, None, Some(&proof_none), &events, true);
        assert!(ranges_none.iter().all(|c| !c.proven && c.label == "candidate"), "ranges: {ranges_none:#?}");
    }

    #[test]
    fn stage2_all_failing_runs_stage3_and_classifies_flake_when_guided_sees_pass() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let cfg = repro_cfg(dir.path(), cap_path);

        // (a) 3/3 uninstrumented reruns fail + 1 isolated rerun fails, but Stage 3 observes passing
        // schedules with 0 failures -> Stage 3 MUST run and classify as FlakeSuspected (never DeterministicFailure).
        let mut exec_pass_only = ScriptedExecutor::new(|order| victim_fail_run(order));
        exec_pass_only.guided = GuidedCheckOutcome {
            total_schedules: 5,
            passed: 5,
            failed: 0,
            failing_run_ids: vec![],
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 5,
                ..Default::default()
            },
            incidental_failing_run_ids: vec![],
        };
        let report_suspected = execute_repro_with_local_env(
            &cap,
            &cfg,
            &matching_local_env(),
            true,
            &exec_pass_only,
        )
        .unwrap();
        assert_eq!(*exec_pass_only.guided_calls.borrow(), 1);
        assert_eq!(
            report_suspected
                .stages
                .iter()
                .find(|s| s.stage == 2)
                .unwrap()
                .status,
            "all_failed"
        );
        match &report_suspected.verdict {
            ReproVerdict::FlakeSuspected { reason } => {
                assert!(reason.contains("3/3"), "{reason}");
                assert!(reason.contains("5 passing run(s)"), "{reason}");
            }
            other => panic!("expected FlakeSuspected, got {other:?}"),
        }

        // (b) 3/3 uninstrumented reruns fail + 1 isolated fails, Stage 3 observes both passing and
        // matching failing schedules, and Stage 4 proves schedule causality -> FlakeProven(Schedule).
        let mut exec_proven = ScriptedExecutor::new(|order| victim_fail_run(order));
        exec_proven.guided = GuidedCheckOutcome {
            total_schedules: 5,
            passed: 2,
            failed: 3,
            failing_run_ids: vec!["fail-race".to_string()],
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 2,
                target_failure: 3,
                ..Default::default()
            },
            incidental_failing_run_ids: vec![],
        };
        exec_proven.records.insert(
            "fail-race".to_string(),
            guided_fail_record("fail-race", VICTIM_FAILURE),
        );
        let mut causal_proof = sample_proof(ProofVerdict::ProvenCausal, None);
        causal_proof.signature_matched = Some(true);
        exec_proven.proof = Some(causal_proof);
        let report_proven = execute_repro_with_local_env(
            &cap,
            &cfg,
            &matching_local_env(),
            true,
            &exec_proven,
        )
        .unwrap();
        assert_eq!(*exec_proven.guided_calls.borrow(), 1);
        assert_eq!(*exec_proven.proved.borrow(), vec!["fail-race".to_string()]);
        assert_eq!(
            report_proven.verdict,
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Schedule
            }
        );

        // (c) 3/3 uninstrumented reruns fail + 1 isolated fails, but Stage 3 executes with 0 passes
        // and 0 failures -> Inconclusive (never DeterministicFailure without Stage 3/4 confirmation).
        let exec_empty = ScriptedExecutor::new(|order| victim_fail_run(order));
        let report_inconclusive = execute_repro_with_local_env(
            &cap,
            &cfg,
            &matching_local_env(),
            true,
            &exec_empty,
        )
        .unwrap();
        assert_eq!(*exec_empty.guided_calls.borrow(), 1);
        assert!(
            matches!(report_inconclusive.verdict, ReproVerdict::Inconclusive { .. }),
            "expected Inconclusive, got {:?}",
            report_inconclusive.verdict
        );
    }

    #[test]
    fn stage2_all_failing_downgrades_proven_deterministic_when_stage3_saw_pass() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let cfg = repro_cfg(dir.path(), cap_path);

        for (passed_field, target_pass_field) in [(2usize, 2usize), (0usize, 1usize)] {
            let mut exec = ScriptedExecutor::new(|order| victim_fail_run(order));
            exec.guided = GuidedCheckOutcome {
                total_schedules: 5,
                passed: passed_field,
                failed: 3,
                failing_run_ids: vec!["fail-1".to_string()],
                outcome_breakdown: OutcomeBreakdown {
                    target_pass: target_pass_field,
                    target_failure: 3,
                    ..Default::default()
                },
                incidental_failing_run_ids: vec![],
            };
            exec.records.insert(
                "fail-1".to_string(),
                guided_fail_record("fail-1", VICTIM_FAILURE),
            );
            let mut det_proof = sample_proof(ProofVerdict::ProvenDeterministic, None);
            det_proof.pivot = None;
            det_proof.flipped_order = None;
            det_proof.signature_matched = Some(true);
            exec.proof = Some(det_proof);

            let report =
                execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec)
                    .unwrap();
            assert_eq!(*exec.guided_calls.borrow(), 1);
            assert_eq!(*exec.proved.borrow(), vec!["fail-1".to_string()]);
            match &report.verdict {
                ReproVerdict::FlakeSuspected { reason } => {
                    assert!(
                        reason.contains("Stage 3 already observed"),
                        "expected Stage 3 pass downgrade reason, got: {reason}"
                    );
                }
                other => panic!(
                    "expected FlakeSuspected downgrade when passed={passed_field}/target_pass={target_pass_field}, got {other:?}"
                ),
            }
        }
    }

    #[test]
    fn stage2_all_failing_confirms_deterministic_only_after_stage3_and_stage4() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let cfg = repro_cfg(dir.path(), cap_path);

        let mut exec = ScriptedExecutor::new(|order| victim_fail_run(order));
        exec.guided = GuidedCheckOutcome {
            total_schedules: 5,
            passed: 0,
            failed: 5,
            failing_run_ids: vec!["fail-det".to_string()],
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 0,
                target_failure: 5,
                ..Default::default()
            },
            incidental_failing_run_ids: vec![],
        };
        exec.records.insert(
            "fail-det".to_string(),
            guided_fail_record("fail-det", VICTIM_FAILURE),
        );
        let mut det_proof = sample_proof(ProofVerdict::ProvenDeterministic, None);
        det_proof.pivot = None;
        det_proof.flipped_order = None;
        det_proof.signature_matched = Some(true);
        exec.proof = Some(det_proof);

        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        assert_eq!(*exec.guided_calls.borrow(), 1);
        assert_eq!(*exec.proved.borrow(), vec!["fail-det".to_string()]);
        assert_eq!(
            report.stages.iter().find(|s| s.stage == 2).unwrap().status,
            "all_failed"
        );
        assert!(report.stages.iter().any(|s| s.stage == 4));
        assert_eq!(report.verdict, ReproVerdict::DeterministicFailure);
    }

    #[test]
    fn order_probe_requires_statistical_separation_before_flake_proven() {
        // Direct Fisher exact test verification:
        // 2/2 vs 2/2 => p = 1 / C(4,2) = 1/6 ≈ 0.1667 > 0.05 (NOT statistically significant).
        let p_2_2 = fisher_exact_one_sided_p(2, 0, 0, 2);
        assert!(p_2_2 > 0.05, "expected p(2,0,0,2) > 0.05, got {p_2_2}");
        assert!((p_2_2 - (1.0 / 6.0)).abs() < 1e-9, "got {p_2_2}");

        // 4/4 vs 4/4 => p = 1 / C(8,4) = 1/70 ≈ 0.0143 > 0.01.
        let p_4_4 = fisher_exact_one_sided_p(4, 0, 0, 4);
        assert!(
            p_4_4 > ORDER_FISHER_ALPHA,
            "expected p(4,0,0,4) > {ORDER_FISHER_ALPHA}, got {p_4_4}"
        );

        // 5/5 vs 5/5 => p = 1 / C(10,5) = 1/252 ≈ 0.00397 < 0.01 (statistically significant).
        let p_5_5 = fisher_exact_one_sided_p(5, 0, 0, 5);
        assert!(
            p_5_5 < ORDER_FISHER_ALPHA,
            "expected p(5,0,0,5) < {ORDER_FISHER_ALPHA}, got {p_5_5}"
        );
        assert!((p_5_5 - (1.0 / 252.0)).abs() < 1e-9, "got {p_5_5}");

        // Partial separation (5/5 fail vs 1/5 fail in isolation): p = 5/210 = 1/42 ≈ 0.0238 > 0.01.
        let p_partial = fisher_exact_one_sided_p(5, 0, 1, 4);
        assert!(p_partial > ORDER_FISHER_ALPHA, "got {p_partial}");

        // Degenerate zero-count group yields 1.0.
        assert_eq!(fisher_exact_one_sided_p(0, 0, 0, 5), 1.0);
        assert_eq!(ORDER_CONFIRM_RUNS, 5);

        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let cfg = repro_cfg(dir.path(), cap_path);
        let plan = build_launch_plan(&cap, &cfg.capsule_path).unwrap();
        let sig = extract_expected_signature_from_capsule(&cap);

        // 1. Clean 5/5 failing-order vs 5/5 isolated pass -> order_dependent == true and FlakeProven(Order).
        let exec_clean = ScriptedExecutor::new(|order| {
            if order.len() > 1 {
                victim_fail_run(order)
            } else {
                victim_pass_run(order)
            }
        });
        let report_clean = execute_repro_with_local_env(
            &cap,
            &cfg,
            &matching_local_env(),
            true,
            &exec_clean,
        )
        .unwrap();
        assert_eq!(
            report_clean.verdict,
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Order
            }
        );
        let op_clean = report_clean.order_probe.as_ref().unwrap();
        assert!(op_clean.order_dependent);
        assert_eq!(op_clean.shuffled_failures, ORDER_CONFIRM_RUNS);
        assert_eq!(op_clean.shuffled_passes, 0);
        assert_eq!(op_clean.isolated_passes, ORDER_CONFIRM_RUNS);
        assert_eq!(op_clean.isolated_failures, 0);
        assert!(op_clean.detail.contains("p=0.0040"), "{}", op_clean.detail);

        // 2. Partial separation: 1 pass in failing order on the 4th run (after 3 Stage 2 failures)
        // must stop confirmation early and yield order_dependent == false.
        let recorded = plan.test_order.clone();
        let recorded_runs = vec![
            victim_fail_run(&recorded),
            victim_fail_run(&recorded),
            victim_fail_run(&recorded),
        ];
        let fo_calls = std::rc::Rc::new(RefCell::new(0usize));
        let fo_calls_ref = fo_calls.clone();
        let exec_fo_pass = ScriptedExecutor::new(move |order| {
            if order.len() > 1 {
                let mut c = fo_calls_ref.borrow_mut();
                *c += 1;
                // First confirmation run passes -> breaks separation immediately.
                victim_pass_run(order)
            } else {
                victim_pass_run(order)
            }
        });
        let probe_fo_pass = measure_order_dependence(
            &exec_fo_pass,
            &plan,
            sig.as_ref(),
            &recorded_runs,
            &[],
            3,
        )
        .unwrap();
        assert!(!probe_fo_pass.order_dependent);
        assert_eq!(*fo_calls.borrow(), 1, "should stop early once fo passes");
        assert_eq!(probe_fo_pass.shuffled_failures, 3);
        assert_eq!(probe_fo_pass.shuffled_passes, 1);

        // 3. Partial separation: failing order fails 5/5, but isolated fails on its 3rd run ->
        // must stop isolated probing early and yield order_dependent == false.
        let iso_calls = std::rc::Rc::new(RefCell::new(0usize));
        let iso_calls_ref = iso_calls.clone();
        let exec_iso_fail = ScriptedExecutor::new(move |order| {
            if order.len() > 1 {
                victim_fail_run(order)
            } else {
                let mut c = iso_calls_ref.borrow_mut();
                *c += 1;
                if *c == 3 {
                    victim_fail_run(order)
                } else {
                    victim_pass_run(order)
                }
            }
        });
        let probe_iso_fail = measure_order_dependence(
            &exec_iso_fail,
            &plan,
            sig.as_ref(),
            &recorded_runs,
            &[],
            3,
        )
        .unwrap();
        assert!(!probe_iso_fail.order_dependent);
        assert_eq!(*iso_calls.borrow(), 3, "should stop early once isolated fails");
        assert_eq!(probe_iso_fail.shuffled_failures, 5);
        assert_eq!(probe_iso_fail.isolated_passes, 2);
        assert_eq!(probe_iso_fail.isolated_failures, 1);
    }

    #[test]
    fn class_level_victim_isolates_concrete_failing_method_not_first_passing_method() {
        let dir = tempdir().unwrap();
        let (mut cap, cap_path) = sample_capsule(dir.path());
        // Class-level failure (`target = "com.example.ExampleTest"`) where the class contains
        // both `alwaysPass` (listed first!) and `alwaysFail` (deterministic failure).
        cap.test_runs = vec![
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some("com.example.AlphaTest".to_string()),
                method_name: "ok".to_string(),
                outcome: "PASSED".to_string(),
                duration_ms: 1,
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 0,
                ..Default::default()
            },
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some("com.example.ExampleTest".to_string()),
                method_name: "alwaysPass".to_string(),
                outcome: "PASSED".to_string(),
                duration_ms: 1,
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 1,
                ..Default::default()
            },
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some("com.example.ExampleTest".to_string()),
                method_name: "alwaysFail".to_string(),
                outcome: "FAILED".to_string(),
                duration_ms: 2,
                failure_message: Some("always fails deterministically".to_string()),
                failure_stack: vec!["at com.example.ExampleTest.alwaysFail(ExampleTest.java:42)".to_string()],
                exception_chain: vec![CapsuleExceptionEntry {
                    r#type: Some("java.lang.AssertionError".to_string()),
                    message: Some("always fails deterministically".to_string()),
                }],
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 2,
                ..Default::default()
            },
        ];
        cap.failures = vec![CapsuleFailure {
            task_path: ":test".to_string(),
            kind: "test_failure".to_string(),
            summary: Some("java.lang.AssertionError: always fails deterministically".to_string()),
            class_name: Some("com.example.ExampleTest".to_string()),
            method_name: None,
            fork: Some("Gradle Test Executor 0".to_string()),
            exception_chain: Vec::new(),
        }];
        let mut plan = build_launch_plan(&cap, &cap_path).unwrap();
        plan.target = "com.example.ExampleTest".to_string();
        assert_eq!(
            plan.test_order,
            vec![
                "com.example.AlphaTest#ok",
                "com.example.ExampleTest#alwaysPass",
                "com.example.ExampleTest#alwaysFail",
            ]
        );

        let recorded_orders = std::rc::Rc::new(RefCell::new(Vec::<Vec<String>>::new()));
        let orders_ref = recorded_orders.clone();
        let det_exec = ScriptedExecutor::new(move |order| {
            orders_ref.borrow_mut().push(order.to_vec());
            let mut r = victim_pass_run(order);
            if order
                .iter()
                .any(|t| t == "com.example.ExampleTest#alwaysFail")
            {
                r.passed = false;
                r.exit_code = Some(1);
                r.passed_tests
                    .retain(|t| t != "com.example.ExampleTest#alwaysFail");
                r.failed_tests.push(UninstrumentedTestFailure {
                    test_id: "com.example.ExampleTest#alwaysFail".to_string(),
                    failure_class: Some("java.lang.AssertionError".to_string()),
                    message: Some("always fails deterministically".to_string()),
                    stack_excerpt:
                        "java.lang.AssertionError: always fails deterministically\n\tat com.example.ExampleTest.alwaysFail(ExampleTest.java:42)"
                            .to_string(),
                });
            }
            r
        });

        let sig = ExpectedSignature::from_exprs(&["always fails deterministically".to_string()]);
        let stage2_runs = vec![
            det_exec.run_uninstrumented(&plan).unwrap(),
            det_exec.run_uninstrumented(&plan).unwrap(),
            det_exec.run_uninstrumented(&plan).unwrap(),
        ];

        // 1) Isolation scope MUST pick `ExampleTest#alwaysFail`, NEVER `ExampleTest#alwaysPass`!
        let probe = measure_order_dependence(
            &det_exec,
            &plan,
            Some(&sig),
            &stage2_runs,
            &[],
            3,
        )
        .unwrap();
        assert!(
            !probe.order_dependent,
            "deterministic failing method must NEVER produce FlakeProven(Order): {probe:?}"
        );
        assert!(probe.isolated_failures >= 1);
        assert_eq!(probe.isolated_passes, 0);
        for run in probe.runs.iter().filter(|r| r.purpose == "isolated") {
            assert_eq!(
                run.order,
                vec!["com.example.ExampleTest#alwaysFail".to_string()],
                "isolation must run the failing method, not alwaysPass"
            );
        }

        // 2) Multiple distinct concrete failing methods (`alwaysFail` + `secondFail`) must be rejected
        //    as ambiguous rather than falsely isolating one method.
        let mut plan_ambig = plan.clone();
        plan_ambig
            .test_order
            .push("com.example.ExampleTest#secondFail".to_string());
        let mut ambig_run = victim_pass_run(&plan_ambig.test_order);
        ambig_run.passed = false;
        ambig_run.exit_code = Some(1);
        ambig_run.failed_tests = vec![
            UninstrumentedTestFailure {
                test_id: "com.example.ExampleTest#alwaysFail".to_string(),
                failure_class: Some("java.lang.AssertionError".to_string()),
                message: Some("always fails deterministically".to_string()),
                stack_excerpt: String::new(),
            },
            UninstrumentedTestFailure {
                test_id: "com.example.ExampleTest#secondFail".to_string(),
                failure_class: Some("java.lang.AssertionError".to_string()),
                message: Some("always fails deterministically".to_string()),
                stack_excerpt: String::new(),
            },
        ];
        let ambig_probe = measure_order_dependence(
            &det_exec,
            &plan_ambig,
            Some(&sig),
            &[ambig_run],
            &[],
            3,
        )
        .unwrap();
        assert!(!ambig_probe.order_dependent);
        assert!(
            ambig_probe.detail.contains("multiple methods"),
            "{}",
            ambig_probe.detail
        );

        // 3) End-to-end `execute_repro_with_local_env` with a class-level victim (`target = ExampleTest`,
        //    `test_order = [AlphaTest#ok, ExampleTest#alwaysPass, ExampleTest#alwaysFail]`):
        //    Stage 2 + Stage 3 MUST isolate `ExampleTest#alwaysFail`, NEVER `ExampleTest#alwaysPass`,
        //    and MUST NOT prove false `FlakeProven(Order)`.
        let (mut e2e_cap, e2e_cap_path) = sample_capsule(dir.path());
        e2e_cap.test_runs = vec![
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some("com.example.AlphaTest".to_string()),
                method_name: "ok".to_string(),
                outcome: "PASSED".to_string(),
                duration_ms: 1,
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 0,
                ..Default::default()
            },
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some("com.example.ExampleTest".to_string()),
                method_name: "alwaysPass".to_string(),
                outcome: "PASSED".to_string(),
                duration_ms: 1,
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 1,
                ..Default::default()
            },
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some("com.example.ExampleTest".to_string()),
                method_name: "alwaysFail".to_string(),
                outcome: "PASSED".to_string(),
                duration_ms: 2,
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 2,
                ..Default::default()
            },
        ];
        e2e_cap.failures = vec![CapsuleFailure {
            task_path: ":test".to_string(),
            kind: "test_failure".to_string(),
            summary: Some("java.lang.AssertionError: always fails deterministically".to_string()),
            class_name: Some("com.example.ExampleTest".to_string()),
            method_name: None,
            fork: Some("Gradle Test Executor 0".to_string()),
            exception_chain: vec![CapsuleExceptionEntry {
                r#type: Some("java.lang.AssertionError".to_string()),
                message: Some("always fails deterministically".to_string()),
            }],
        }];
        let e2e_plan = build_launch_plan(&e2e_cap, &e2e_cap_path).unwrap();
        assert_eq!(e2e_plan.target, "com.example.ExampleTest");
        let e2e_cfg = repro_cfg(dir.path(), e2e_cap_path);
        let mut e2e_det_proof = sample_proof(ProofVerdict::ProvenDeterministic, None);
        e2e_det_proof.pivot = None;
        e2e_det_proof.flipped_order = None;
        e2e_det_proof.signature_matched = Some(true);
        let mut e2e_exec = ScriptedExecutor::new(move |order| {
            let mut r = victim_pass_run(order);
            if order
                .iter()
                .any(|t| t == "com.example.ExampleTest#alwaysFail")
            {
                r.passed = false;
                r.exit_code = Some(1);
                r.passed_tests
                    .retain(|t| t != "com.example.ExampleTest#alwaysFail");
                r.failed_tests.push(UninstrumentedTestFailure {
                    test_id: "com.example.ExampleTest#alwaysFail".to_string(),
                    failure_class: Some("java.lang.AssertionError".to_string()),
                    message: Some("always fails deterministically".to_string()),
                    stack_excerpt:
                        "java.lang.AssertionError: always fails deterministically".to_string(),
                });
            }
            r
        });
        e2e_exec.guided = GuidedCheckOutcome {
            total_schedules: 5,
            passed: 0,
            failed: 5,
            failing_run_ids: vec!["det-fail".to_string()],
            outcome_breakdown: OutcomeBreakdown {
                target_failure: 5,
                ..Default::default()
            },
            incidental_failing_run_ids: Vec::new(),
        };
        e2e_exec.records.insert(
            "det-fail".to_string(),
            guided_fail_record(
                "det-fail",
                "java.lang.AssertionError: always fails deterministically",
            ),
        );
        e2e_exec.proof = Some(e2e_det_proof);
        let e2e_report = execute_repro_with_local_env(
            &e2e_cap,
            &e2e_cfg,
            &matching_local_env(),
            true,
            &e2e_exec,
        )
        .unwrap();
        assert_eq!(e2e_report.verdict, ReproVerdict::DeterministicFailure);
        let op = e2e_report.order_probe.as_ref().unwrap();
        assert!(!op.order_dependent);
        for run in op.runs.iter().filter(|r| r.purpose == "isolated") {
            assert_eq!(
                run.order,
                vec!["com.example.ExampleTest#alwaysFail".to_string()]
            );
        }
    }

    #[test]
    fn stage4_proven_deterministic_downgrades_when_stage2_victim_passed() {
        let dir = tempdir().unwrap();
        let (mut cap, cap_path) = sample_capsule(dir.path());
        cap.test_runs = vec![CapsuleTestRun {
            task_path: ":test".to_string(),
            class_name: Some("com.example.ExampleTest".to_string()),
            method_name: "sometimesFail".to_string(),
            outcome: "PASSED".to_string(),
            duration_ms: 1,
            fork: Some("Gradle Test Executor 0".to_string()),
            order: 1,
            ..Default::default()
        }];
        cap.failures = vec![CapsuleFailure {
            task_path: ":test".to_string(),
            kind: "test_failure".to_string(),
            summary: Some("java.lang.AssertionError: intermittent failure".to_string()),
            class_name: Some("com.example.ExampleTest".to_string()),
            method_name: Some("sometimesFail".to_string()),
            fork: Some("Gradle Test Executor 0".to_string()),
            exception_chain: vec![CapsuleExceptionEntry {
                r#type: Some("java.lang.AssertionError".to_string()),
                message: Some("intermittent failure".to_string()),
            }],
        }];
        let cfg = repro_cfg(dir.path(), cap_path);
        let mut det_proof = sample_proof(ProofVerdict::ProvenDeterministic, None);
        det_proof.pivot = None;
        det_proof.flipped_order = None;
        det_proof.signature_matched = Some(true);

        // Stage 2 victim passes uninstrumented, while Stage 3 sees 0 guided passes and 1 failure,
        // and Stage 4 returns ProvenDeterministic -> must downgrade to FlakeSuspected.
        let mut exec = ScriptedExecutor::new(|order| {
            let mut r = victim_pass_run(order);
            r.passed_tests = order.to_vec();
            r
        });
        exec.guided = GuidedCheckOutcome {
            total_schedules: 2,
            passed: 0,
            failed: 2,
            failing_run_ids: vec!["guided-fail-1".to_string()],
            outcome_breakdown: OutcomeBreakdown {
                target_failure: 2,
                ..Default::default()
            },
            incidental_failing_run_ids: Vec::new(),
        };
        exec.records.insert(
            "guided-fail-1".to_string(),
            guided_fail_record("guided-fail-1", "java.lang.AssertionError: intermittent failure"),
        );
        exec.proof = Some(det_proof);

        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        match &report.verdict {
            ReproVerdict::FlakeSuspected { reason } => {
                assert!(
                    reason.contains("uninstrumented victim rerun(s)"),
                    "unexpected downgrade reason: {reason}"
                );
            }
            other => panic!("expected FlakeSuspected downgrade, got {other:?}"),
        }
    }

    #[test]
    fn build_launch_plan_and_repro_reject_unmatched_failing_task_launch() {
        let dir = tempdir().unwrap();
        let (mut base_cap, cap_path) = sample_capsule(dir.path());
        // Only `:unitTest` has launch metadata.
        base_cap.test_launches = vec![CapsuleTestLaunch {
            task_path: ":unitTest".to_string(),
            jdk_version: Some("17".to_string()),
            jdk_home: Some("/jdk/17".to_string()),
            executable: Some("/jdk/17/bin/java".to_string()),
            jvm_args: vec![],
            classpath: base_cap.test_launches[0].classpath.clone(),
            system_properties: BTreeMap::new(),
            env_vars: BTreeMap::new(),
            working_dir: Some(dir.path().display().to_string()),
            max_parallel_forks: Some(1),
            fork_every: Some(0),
        }];
        base_cap.test_runs.clear();
        base_cap.failures.clear();
        base_cap.tasks.clear();

        assert!(select_launch_for_task(&base_cap, ":integrationTest").is_none());
        assert!(select_launch_for_task(&base_cap, ":unitTest").is_some());

        // Case A: failing test run in `:integrationTest`, passing run in `:unitTest`.
        let mut cap_a = base_cap.clone();
        cap_a.test_runs = vec![
            CapsuleTestRun {
                task_path: ":unitTest".to_string(),
                class_name: Some("com.example.UnitTest".to_string()),
                method_name: "ok".to_string(),
                outcome: "PASSED".to_string(),
                order: 0,
                ..Default::default()
            },
            CapsuleTestRun {
                task_path: ":integrationTest".to_string(),
                class_name: Some("com.example.IntegrationTest".to_string()),
                method_name: "fails".to_string(),
                outcome: "FAILED".to_string(),
                order: 1,
                ..Default::default()
            },
        ];

        // Case B: failure recorded in `capsule.failures` under `:integrationTest` with empty test_runs.
        let mut cap_b = base_cap.clone();
        cap_b.failures = vec![CapsuleFailure {
            task_path: ":integrationTest".to_string(),
            kind: "test_failure".to_string(),
            summary: Some("Boom".to_string()),
            class_name: Some("com.example.IntegrationTest".to_string()),
            method_name: Some("fails".to_string()),
            fork: None,
            exception_chain: vec![],
        }];

        // Case C: only `capsule.tasks` records `:integrationTest` FAILED.
        let mut cap_c = base_cap;
        cap_c.tasks = vec![CapsuleTaskRecord {
            order: 0,
            task_path: ":integrationTest".to_string(),
            start_ms: 0,
            duration_ms: 10,
            outcome: "FAILED".to_string(),
            failure_summary: Some("failed".to_string()),
            exception_chain: vec![],
        }];

        let cfg = repro_cfg(dir.path(), cap_path.clone());
        let exec = ScriptedExecutor::new(|order| victim_pass_run(order));

        for cap in [cap_a, cap_b, cap_c] {
            let err = build_launch_plan(&cap, &cap_path).unwrap_err().to_string();
            assert!(
                err.contains(":integrationTest"),
                "expected missing launch error for :integrationTest, got: {err}"
            );

            let report =
                execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec)
                    .unwrap();
            assert!(report.launch_plan.is_none());
            match &report.verdict {
                ReproVerdict::Inconclusive { reason } => {
                    assert!(
                        reason.contains(":integrationTest"),
                        "unexpected inconclusive reason: {reason}"
                    );
                }
                other => panic!("expected Inconclusive verdict, got {other:?}"),
            }
        }
    }

    #[test]
    fn q_rust_04_contradictory_structured_exception_never_overridden_by_stdout_stderr() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let sig = extract_expected_signature_from_capsule(&cap).expect("capsule signature");
        assert_eq!(sig.exception_type.as_deref(), Some("AssertionError"));

        // 1. Structured victim failure with `OtherError`, empty `stack_excerpt`, and single
        // failed test must NEVER become `FailedMatching` even when process-wide stdout/stderr
        // contain unrelated logs matching the capsule signature.
        let mut run_with_other_error = victim_pass_run(&[A.to_string(), VICTIM.to_string()]);
        run_with_other_error.passed = false;
        run_with_other_error.exit_code = Some(1);
        run_with_other_error.passed_tests.retain(|t| t != VICTIM);
        run_with_other_error.failed_tests.push(UninstrumentedTestFailure {
            test_id: VICTIM.to_string(),
            failure_class: Some("com.example.OtherError".to_string()),
            message: Some("unrelated crash".to_string()),
            stack_excerpt: String::new(),
        });
        run_with_other_error.stdout =
            "INFO unrelated log: AssertionError: stale read at com.example.RaceTest.testRace(RaceTest.java:88)\n"
                .to_string();
        run_with_other_error.stderr =
            "WARN cached log: java.lang.AssertionError: stale read at com.example.RaceTest.testRace(RaceTest.java:88)\n"
                .to_string();

        assert_eq!(
            classify_victim_outcome(&run_with_other_error, VICTIM, Some(&sig)),
            VictimOutcome::FailedUnmatched
        );

        // Same when `failure_class` is None and the contradictory exception type is in `message`.
        let mut run_msg_other = run_with_other_error.clone();
        run_msg_other.failed_tests[0].failure_class = None;
        run_msg_other.failed_tests[0].message = Some("OtherError: different bug".to_string());
        assert_eq!(
            classify_victim_outcome(&run_msg_other, VICTIM, Some(&sig)),
            VictimOutcome::FailedUnmatched
        );

        // Stage 2 & Stage 3 must classify all reruns as unmatched and return Inconclusive
        // (never `all_failed`, `DeterministicFailure`, or `FlakeProven(Order)`).
        let cfg = repro_cfg(dir.path(), cap_path);
        let exec = ScriptedExecutor::new(move |order| {
            let mut r = victim_pass_run(order);
            if order.len() > 1 {
                r.passed = false;
                r.exit_code = Some(1);
                r.passed_tests.retain(|t| t != VICTIM);
                r.failed_tests.push(UninstrumentedTestFailure {
                    test_id: VICTIM.to_string(),
                    failure_class: Some("OtherError".to_string()),
                    message: Some("unrelated crash".to_string()),
                    stack_excerpt: String::new(),
                });
                r.stdout = format!("log: {VICTIM_FAILURE}");
            }
            r
        });
        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        assert!(
            matches!(report.verdict, ReproVerdict::Inconclusive { .. }),
            "expected Inconclusive verdict, got {:?}",
            report.verdict
        );
        assert_eq!(report.unmatched_failures, 3);
        assert_eq!(report.signature_matched_runs, 0);

        // 2. When the structured exception type MATCHES `sig.exception_type` and `stack_excerpt`
        // is empty (e.g. ASSERTION_ENTRY without `.worker_result.json`), fallback to stderr works.
        let mut run_matching_exc = victim_pass_run(&[VICTIM.to_string()]);
        run_matching_exc.passed = false;
        run_matching_exc.exit_code = Some(1);
        run_matching_exc.passed_tests.clear();
        run_matching_exc.failed_tests.push(UninstrumentedTestFailure {
            test_id: VICTIM.to_string(),
            failure_class: Some("java.lang.AssertionError".to_string()),
            message: None,
            stack_excerpt: String::new(),
        });
        run_matching_exc.stderr = VICTIM_FAILURE.to_string();
        assert_eq!(
            classify_victim_outcome(&run_matching_exc, VICTIM, Some(&sig)),
            VictimOutcome::FailedMatching
        );
    }

    #[test]
    fn ad_rust_01_structured_exception_checked_with_non_empty_stack_and_real_cause_chains() {
        let dir = tempdir().unwrap();
        let (cap, _) = sample_capsule(dir.path());
        let sig = extract_expected_signature_from_capsule(&cap).expect("capsule signature");
        assert_eq!(sig.exception_type.as_deref(), Some("AssertionError"));

        // 1. Explicit contradicting `failure_class` with non-empty `stack_excerpt` and arbitrary
        //    message substring mentioning `AssertionError` must still be rejected.
        let mut run_contradict_non_empty = victim_pass_run(&[VICTIM.to_string()]);
        run_contradict_non_empty.passed = false;
        run_contradict_non_empty.exit_code = Some(1);
        run_contradict_non_empty.passed_tests.clear();
        run_contradict_non_empty
            .failed_tests
            .push(UninstrumentedTestFailure {
                test_id: VICTIM.to_string(),
                failure_class: Some("java.lang.NullPointerException".to_string()),
                message: Some("AssertionError: stale read was expected earlier".to_string()),
                stack_excerpt: "java.lang.NullPointerException: AssertionError: stale read was expected earlier\n\tat com.example.RaceTest.testRace(RaceTest.java:88)".to_string(),
            });
        assert_eq!(
            classify_victim_outcome(&run_contradict_non_empty, VICTIM, Some(&sig)),
            VictimOutcome::FailedUnmatched
        );

        // 2. Multi-line message injection containing `Caused by: java.lang.AssertionError` echoed
        //    in stack_excerpt must NOT spoof a nested cause.
        let mut run_spoofed_cause = victim_pass_run(&[VICTIM.to_string()]);
        run_spoofed_cause.passed = false;
        run_spoofed_cause.exit_code = Some(1);
        run_spoofed_cause.passed_tests.clear();
        let spoof_msg = "failed\nCaused by: java.lang.AssertionError: stale read";
        run_spoofed_cause
            .failed_tests
            .push(UninstrumentedTestFailure {
                test_id: VICTIM.to_string(),
                failure_class: Some("java.lang.IllegalStateException".to_string()),
                message: Some(spoof_msg.to_string()),
                stack_excerpt: format!(
                    "java.lang.IllegalStateException: {spoof_msg}\n\tat com.example.RaceTest.testRace(RaceTest.java:88)"
                ),
            });
        assert_eq!(
            classify_victim_outcome(&run_spoofed_cause, VICTIM, Some(&sig)),
            VictimOutcome::FailedUnmatched
        );

        // 3. `failure_class == None` with contradicting exception type in `message` or leading
        //    `stack_excerpt` header and non-empty stack is also rejected.
        let mut run_msg_header_contradict = run_contradict_non_empty.clone();
        run_msg_header_contradict.failed_tests[0].failure_class = None;
        run_msg_header_contradict.failed_tests[0].message =
            Some("com.example.OtherError: AssertionError: stale read".to_string());
        assert_eq!(
            classify_victim_outcome(&run_msg_header_contradict, VICTIM, Some(&sig)),
            VictimOutcome::FailedUnmatched
        );

        let mut run_stack_header_contradict = run_contradict_non_empty.clone();
        run_stack_header_contradict.failed_tests[0].failure_class = None;
        run_stack_header_contradict.failed_tests[0].message = None;
        run_stack_header_contradict.failed_tests[0].stack_excerpt =
            "com.example.OtherError: expected AssertionError: stale read\n\tat com.example.RaceTest.testRace(RaceTest.java:88)".to_string();
        assert_eq!(
            classify_victim_outcome(&run_stack_header_contradict, VICTIM, Some(&sig)),
            VictimOutcome::FailedUnmatched
        );

        // 4. Genuine nested `Caused by:` exception chain under a wrapper exception matches,
        //    including when `.worker_result.json` has >12 outer frames before `Caused by:`.
        let wrapped_dir = tempdir().unwrap();
        let mut outer_frames = String::from("java.util.concurrent.ExecutionException: wrapper");
        for i in 1..=14 {
            outer_frames.push_str(&format!("\n\tat com.example.Wrapper.f{i}(Wrapper.java:{i})"));
        }
        outer_frames.push_str(
            "\nCaused by: java.lang.AssertionError: stale read\n\tat com.example.RaceTest.testRace(RaceTest.java:88)",
        );
        fs::write(
            wrapped_dir.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail",
                "targetReached": true,
                "failureClass": "java.util.concurrent.ExecutionException",
                "failureMessage": "wrapper",
                "stackTrace": outer_frames,
            })
            .to_string(),
        )
        .unwrap();
        let mut wrapped_run = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            ..Default::default()
        };
        apply_uninstrumented_run_dir_evidence(
            &mut wrapped_run,
            wrapped_dir.path(),
            &[VICTIM.to_string()],
        );
        assert_eq!(
            classify_victim_outcome(&wrapped_run, VICTIM, Some(&sig)),
            VictimOutcome::FailedMatching
        );
    }

    #[test]
    fn ad_rust_02_exact_frame_parsing_preserves_explicit_outcomes_and_treats_ambiguity_unattributed()
    {
        // 1. Class-suffix lookalike & prose mention never match `AlphaTest#testOk`.
        let suffix_dir = tempdir().unwrap();
        let order = vec![A.to_string(), VICTIM.to_string()];
        fs::write(
            suffix_dir.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail",
                "targetReached": true,
                "failureClass": "java.lang.RuntimeException",
                "failureMessage": "com.example.AlphaTest.testOk() failed",
                "stackTrace": "java.lang.RuntimeException: com.example.AlphaTest.testOk() failed\n\tat com.other.SubAlphaTest.testOk(SubAlphaTest.java:5)\n\tat org.evil.com.example.AlphaTest.testOk(AlphaTest.java:9)",
            })
            .to_string(),
        )
        .unwrap();
        let mut suffix_res = UninstrumentedRunResult::default();
        apply_uninstrumented_run_dir_evidence(&mut suffix_res, suffix_dir.path(), &order);
        assert_eq!(suffix_res.failed_tests.len(), 1);
        assert_eq!(
            suffix_res.failed_tests[0].test_id, "",
            "suffix lookalike and prose must remain unattributed"
        );

        // 2. Java 9+ module/classloader prefix parses into exact class and method components.
        let mod_dir = tempdir().unwrap();
        fs::write(
            mod_dir.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail",
                "targetReached": true,
                "failureClass": "java.lang.NullPointerException",
                "failureMessage": "boom",
                "stackTrace": "java.lang.NullPointerException: boom\n\tat app//com.example.AlphaTest.testOk(AlphaTest.java:3)",
            })
            .to_string(),
        )
        .unwrap();
        let mut mod_res = UninstrumentedRunResult::default();
        apply_uninstrumented_run_dir_evidence(&mut mod_res, mod_dir.path(), &order);
        assert_eq!(mod_res.failed_tests[0].test_id, A);

        // 3. Ambiguous multi-test frames in stack trace -> unattributed.
        let ambig_dir = tempdir().unwrap();
        fs::write(
            ambig_dir.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail",
                "targetReached": true,
                "failureClass": "java.lang.IllegalStateException",
                "failureMessage": "ambiguous",
                "stackTrace": "java.lang.IllegalStateException: ambiguous\n\tat com.example.AlphaTest.testOk(AlphaTest.java:3)\n\tat com.example.RaceTest.testRace(RaceTest.java:88)",
            })
            .to_string(),
        )
        .unwrap();
        let mut ambig_res = UninstrumentedRunResult::default();
        apply_uninstrumented_run_dir_evidence(&mut ambig_res, ambig_dir.path(), &order);
        assert_eq!(ambig_res.failed_tests.len(), 1);
        assert_eq!(ambig_res.failed_tests[0].test_id, "");

        // 4. Conflict with explicit PASS + explicit FAIL in `events.jsonl`:
        //    `AlphaTest#testOk` explicitly passed and `RaceTest#testRace` explicitly failed
        //    `AssertionError`, while `.worker_result.json` stack points to `AlphaTest.testOk`.
        //    Explicit pass/fail outcomes MUST be preserved!
        let conflict_dir = tempdir().unwrap();
        fs::write(
            conflict_dir.path().join("events.jsonl"),
            format!(
                "{}\n{}\n",
                format_args!(r#"{{"step":0,"t":0,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"","res":"{A}","detail":""}}"#),
                format_args!(r#"{{"step":1,"t":1,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"","res":"{VICTIM}","detail":"AssertionError"}}"#),
            ),
        )
        .unwrap();
        fs::write(
            conflict_dir.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail",
                "targetReached": true,
                "failureClass": "java.lang.AssertionError",
                "failureMessage": "stale read",
                "stackTrace": "java.lang.AssertionError: stale read\n\tat com.example.AlphaTest.testOk(AlphaTest.java:10)",
            })
            .to_string(),
        )
        .unwrap();
        let mut conflict_res = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            ..Default::default()
        };
        apply_uninstrumented_run_dir_evidence(&mut conflict_res, conflict_dir.path(), &order);
        assert_eq!(conflict_res.passed_tests, vec![A.to_string()]);
        assert_eq!(conflict_res.failed_tests.len(), 1);
        assert_eq!(conflict_res.failed_tests[0].test_id, VICTIM);
        assert_eq!(
            conflict_res.failed_tests[0].message.as_deref(),
            Some("stale read")
        );

        // 5. Explicit PASS in `events.jsonl` with no failed entry must stay in `passed_tests`
        //    even when `.worker_result.json` stack points to that test (including single-test order).
        let single_pass_dir = tempdir().unwrap();
        fs::write(
            single_pass_dir.path().join("events.jsonl"),
            format!(
                "{}\n",
                format_args!(r#"{{"step":0,"t":0,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"","res":"{A}","detail":""}}"#),
            ),
        )
        .unwrap();
        fs::write(
            single_pass_dir.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail",
                "targetReached": true,
                "failureClass": "java.lang.RuntimeException",
                "failureMessage": "teardown boom",
                "stackTrace": "java.lang.RuntimeException: teardown boom\n\tat com.example.AlphaTest.testOk(AlphaTest.java:15)",
            })
            .to_string(),
        )
        .unwrap();
        let mut single_pass_res = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            ..Default::default()
        };
        apply_uninstrumented_run_dir_evidence(
            &mut single_pass_res,
            single_pass_dir.path(),
            &[A.to_string()],
        );
        assert_eq!(single_pass_res.passed_tests, vec![A.to_string()]);
        assert_eq!(single_pass_res.failed_tests.len(), 1);
        assert_eq!(single_pass_res.failed_tests[0].test_id, "");
        assert_eq!(
            classify_victim_outcome(&single_pass_res, A, None),
            VictimOutcome::Passed
        );
    }

    #[test]
    fn ad_rust_05_normalize_test_id_is_runtime_aware_for_pytest_parentheses_and_jvm_sigs() {
        let py_case1 = "test_demo.py::test_value[case(1)]";
        let py_case2 = "test_demo.py::test_value[case(2)]";
        assert_eq!(normalize_test_id(py_case1), py_case1);
        assert_eq!(normalize_test_id(py_case2), py_case2);
        assert_eq!(
            normalize_test_id("tests/sub/test_demo.py::TestCls::test_value[a(1)-b(2)]"),
            "tests/sub/test_demo.py::TestCls::test_value[a(1)-b(2)]"
        );
        assert_eq!(
            normalize_test_id("test_value[case(1)]"),
            "test_value[case(1)]"
        );
        assert!(!test_id_matches_victim(py_case1, py_case2));
        assert!(test_id_matches_victim(py_case1, py_case1));

        // JVM method parameter signatures still normalize cleanly.
        assert_eq!(
            normalize_test_id("com.example.RaceTest#testRace()"),
            "com.example.RaceTest#testRace"
        );
        assert_eq!(
            normalize_test_id("com.example.RaceTest#testRace(java.lang.String, int)"),
            "com.example.RaceTest#testRace"
        );
        assert!(test_id_matches_victim(
            "com.example.RaceTest#testRace",
            "com.example.RaceTest#testRace(String)"
        ));
        assert!(test_id_matches_victim(
            "com.example.RaceTest#testRace()",
            "com.example.RaceTest"
        ));
    }

    #[test]
    fn ae_rust_01_class_level_victim_isolated_pass_requires_aggregate_success_and_preserves_stack_method()
    {
        let cls = "com.example.ExampleTest";
        let m_pass = "com.example.ExampleTest#alwaysPass";
        let m_fail = "com.example.ExampleTest#alwaysFail";
        let sig_rt = ExpectedSignature::from_exprs(&["RuntimeException".to_string()]);
        let sig_assert = ExpectedSignature::from_exprs(&["AssertionError".to_string()]);

        // 1. Class-level launch `[ExampleTest]` where `alwaysPass` passed (`ASSERTION_ENTRY`) and
        //    `alwaysFail` threw a non-assertion `RuntimeException` with stack frame establishing
        //    `ExampleTest.alwaysFail` preserves concrete method attribution `ExampleTest#alwaysFail`.
        let stack_dir = tempdir().unwrap();
        fs::write(
            stack_dir.path().join("events.jsonl"),
            format!(
                "{}\n",
                format_args!(r#"{{"step":0,"t":0,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"","res":"{m_pass}","detail":""}}"#),
            ),
        )
        .unwrap();
        fs::write(
            stack_dir.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail",
                "targetReached": true,
                "failureClass": "java.lang.RuntimeException",
                "failureMessage": "boom",
                "stackTrace": "java.lang.RuntimeException: boom\n\tat com.example.ExampleTest.alwaysFail(ExampleTest.java:42)",
            })
            .to_string(),
        )
        .unwrap();
        let mut stack_res = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            ..Default::default()
        };
        apply_uninstrumented_run_dir_evidence(&mut stack_res, stack_dir.path(), &[cls.to_string()]);
        assert_eq!(stack_res.passed_tests, vec![m_pass.to_string()]);
        assert_eq!(stack_res.failed_tests.len(), 1);
        assert_eq!(stack_res.failed_tests[0].test_id, m_fail);
        assert_eq!(
            classify_victim_outcome(&stack_res, cls, Some(&sig_rt)),
            VictimOutcome::FailedMatching
        );
        assert_eq!(
            classify_victim_outcome(&stack_res, cls, Some(&sig_assert)),
            VictimOutcome::FailedUnmatched
        );

        // 2. Failing isolated launch `[ExampleTest#alwaysPass, ExampleTest#alwaysFail]` where
        //    `alwaysPass` passed and `alwaysFail` threw an unattributed non-assertion exception
        //    (helper frame only -> `test_id == ""`) MUST NEVER be classified as `Passed`.
        let unattr_dir = tempdir().unwrap();
        fs::write(
            unattr_dir.path().join("events.jsonl"),
            format!(
                "{}\n",
                format_args!(r#"{{"step":0,"t":0,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"","res":"{m_pass}","detail":""}}"#),
            ),
        )
        .unwrap();
        fs::write(
            unattr_dir.path().join(".worker_result.json"),
            serde_json::json!({
                "status": "fail",
                "targetReached": true,
                "failureClass": "java.lang.RuntimeException",
                "failureMessage": "boom",
                "stackTrace": "java.lang.RuntimeException: boom\n\tat com.example.Helper.crash(Helper.java:9)",
            })
            .to_string(),
        )
        .unwrap();
        let mut unattr_res = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            ..Default::default()
        };
        apply_uninstrumented_run_dir_evidence(
            &mut unattr_res,
            unattr_dir.path(),
            &[m_pass.to_string(), m_fail.to_string()],
        );
        assert_eq!(unattr_res.failed_tests[0].test_id, "");
        assert_eq!(
            classify_victim_outcome(&unattr_res, cls, None),
            VictimOutcome::Unknown
        );
        assert_eq!(
            classify_victim_outcome(&unattr_res, cls, Some(&sig_rt)),
            VictimOutcome::Unknown
        );
        assert_eq!(
            classify_victim_outcome(&unattr_res, cls, Some(&sig_assert)),
            VictimOutcome::FailedUnmatched
        );

        // 3. Failing isolated launch with no failure entry or incomplete method passes also
        //    never classifies as `Passed`; only affirmative aggregate success yields `Passed`.
        let fail_no_entry = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            order: vec![m_pass.to_string(), m_fail.to_string()],
            runner_started: Some(true),
            passed_tests: vec![m_pass.to_string()],
            ..Default::default()
        };
        assert_eq!(
            classify_victim_outcome(&fail_no_entry, cls, None),
            VictimOutcome::Unknown
        );

        let partial_pass = UninstrumentedRunResult {
            passed: true,
            exit_code: Some(0),
            order: vec![m_pass.to_string(), m_fail.to_string()],
            runner_started: Some(true),
            passed_tests: vec![m_pass.to_string()],
            ..Default::default()
        };
        assert_eq!(
            classify_victim_outcome(&partial_pass, cls, None),
            VictimOutcome::Unknown
        );

        let full_pass = victim_pass_run(&[m_pass.to_string(), m_fail.to_string()]);
        assert_eq!(
            classify_victim_outcome(&full_pass, cls, None),
            VictimOutcome::Passed
        );

        // 4. End-to-end `measure_order_dependence` with a class-level victim where isolated
        //    `[alwaysPass, alwaysFail]` passes `alwaysPass` and throws an unattributed non-assertion
        //    exception must NEVER prove `order_dependent`.
        let dir = tempdir().unwrap();
        let (mut cap, cap_path) = sample_capsule(dir.path());
        cap.test_runs = vec![
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some("com.example.AlphaTest".to_string()),
                method_name: "testOk".to_string(),
                outcome: "PASSED".to_string(),
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 0,
                ..Default::default()
            },
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some("com.example.ExampleTest".to_string()),
                method_name: "alwaysPass".to_string(),
                outcome: "PASSED".to_string(),
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 1,
                ..Default::default()
            },
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some("com.example.ExampleTest".to_string()),
                method_name: "alwaysFail".to_string(),
                outcome: "FAILED".to_string(),
                failure_message: Some("boom".to_string()),
                exception_chain: vec![CapsuleExceptionEntry {
                    r#type: Some("java.lang.RuntimeException".to_string()),
                    message: Some("boom".to_string()),
                }],
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 2,
                ..Default::default()
            },
        ];
        cap.failures = vec![CapsuleFailure {
            task_path: ":test".to_string(),
            kind: "test_failure".to_string(),
            summary: Some("java.lang.RuntimeException: boom".to_string()),
            class_name: Some("com.example.ExampleTest".to_string()),
            method_name: None,
            fork: Some("Gradle Test Executor 0".to_string()),
            exception_chain: Vec::new(),
        }];
        let mut plan = build_launch_plan(&cap, &cap_path).unwrap();
        plan.target = cls.to_string();

        let exec = ScriptedExecutor::new(move |order| {
            let mut r = unattr_res.clone();
            r.order = order.to_vec();
            r
        });
        let probe = measure_order_dependence(&exec, &plan, Some(&sig_rt), &[], &[], 3).unwrap();
        assert!(!probe.order_dependent);
        assert_ne!(probe.isolated_passed, Some(true));
        assert_eq!(probe.isolated_passes, 0);
    }

    #[test]
    fn ae_rust_05_order_probe_uses_strict_predecessors_and_requires_exact_pair_for_shortcut() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = three_test_capsule(dir.path());
        let sig = extract_expected_signature_from_capsule(&cap);
        let after = "com.example.AfterTest#testAfter";

        // 1. `[VICTIM, AFTER]` has NO test preceding `VICTIM` in `recorded`: must exit early
        //    without running `[AFTER, VICTIM]` or blaming `AFTER`.
        let mut plan_no_pred = build_launch_plan(&cap, &cap_path).unwrap();
        plan_no_pred.test_order = vec![VICTIM.to_string(), after.to_string()];
        let seen_no_pred = std::rc::Rc::new(RefCell::new(Vec::<Vec<String>>::new()));
        let seen_no_pred_ref = seen_no_pred.clone();
        let exec_no_pred = ScriptedExecutor::new(move |order| {
            seen_no_pred_ref.borrow_mut().push(order.to_vec());
            if order.iter().any(|t| t == after) {
                victim_fail_run(order)
            } else {
                victim_pass_run(order)
            }
        });
        let probe_no_pred =
            measure_order_dependence(&exec_no_pred, &plan_no_pred, sig.as_ref(), &[], &[], 3)
                .unwrap();
        assert!(!probe_no_pred.order_dependent);
        assert_eq!(probe_no_pred.polluter, None);
        assert!(probe_no_pred.detail.contains("no test before the victim"));
        assert!(seen_no_pred.borrow().is_empty());

        // 2a. `[A, VICTIM, AFTER]` fails in Stage 2: `fo` is `[A, VICTIM, AFTER]` != `[A, VICTIM]`,
        //     so single-predecessor shortcut MUST NOT trigger; `[A, VICTIM]` is launched explicitly.
        //     When `[A, VICTIM]` fails, `A` is confirmed as `polluter`.
        let mut plan_trailing = build_launch_plan(&cap, &cap_path).unwrap();
        plan_trailing.test_order = vec![A.to_string(), VICTIM.to_string(), after.to_string()];
        let recorded_fail = vec![
            victim_fail_run(&plan_trailing.test_order),
            victim_fail_run(&plan_trailing.test_order),
            victim_fail_run(&plan_trailing.test_order),
        ];
        let exec_pair_fails = ScriptedExecutor::new(|order| {
            let a_pos = order.iter().position(|t| t == A);
            let v_pos = order.iter().position(|t| t == VICTIM);
            if matches!((a_pos, v_pos), (Some(ap), Some(vp)) if ap < vp) {
                victim_fail_run(order)
            } else {
                victim_pass_run(order)
            }
        });
        let probe_pair_confirmed = measure_order_dependence(
            &exec_pair_fails,
            &plan_trailing,
            sig.as_ref(),
            &recorded_fail,
            &[],
            3,
        )
        .unwrap();
        assert!(probe_pair_confirmed.order_dependent);
        assert_eq!(probe_pair_confirmed.polluter.as_deref(), Some(A));
        assert!(
            probe_pair_confirmed.runs.iter().any(|r| {
                r.purpose == "pair"
                    && r.order == vec![A.to_string(), VICTIM.to_string()]
                    && r.victim_outcome == VictimOutcome::FailedMatching
            }),
            "must execute [A, VICTIM] explicitly when failing order is [A, VICTIM, AFTER]"
        );

        // 2b. Same `[A, VICTIM, AFTER]`, except `[A, VICTIM]` PASSES (failure required `AFTER`):
        //     explicit `[A, VICTIM]` probe passes so `polluter` stays `None` (unconfirmed).
        let exec_pair_passes = ScriptedExecutor::new(move |order| {
            let has_after = order.iter().any(|t| t == after);
            let has_a = order.iter().any(|t| t == A);
            if has_a && has_after {
                victim_fail_run(order)
            } else {
                victim_pass_run(order)
            }
        });
        let probe_pair_unconfirmed = measure_order_dependence(
            &exec_pair_passes,
            &plan_trailing,
            sig.as_ref(),
            &recorded_fail,
            &[],
            3,
        )
        .unwrap();
        assert!(probe_pair_unconfirmed.order_dependent);
        assert_eq!(probe_pair_unconfirmed.polluter, None);
        assert!(probe_pair_unconfirmed.runs.iter().any(|r| {
            r.purpose == "pair"
                && r.order == vec![A.to_string(), VICTIM.to_string()]
                && r.victim_outcome == VictimOutcome::Passed
        }));

        // 3. `[A, B, VICTIM, AFTER]` with 0 Stage 2 failures: shuffled orders and pair/complement
        //    probes must ONLY include `[A, B]`, never moving `AFTER` before `VICTIM`.
        let mut plan_multi = build_launch_plan(&cap, &cap_path).unwrap();
        plan_multi.test_order = vec![
            A.to_string(),
            B.to_string(),
            VICTIM.to_string(),
            after.to_string(),
        ];
        let exec_multi = ScriptedExecutor::new(move |order| {
            let a_pos = order.iter().position(|t| t == A);
            let after_pos = order.iter().position(|t| t == after);
            let v_pos = order.iter().position(|t| t == VICTIM);
            if matches!((a_pos, v_pos), (Some(ap), Some(vp)) if ap < vp)
                || matches!((after_pos, v_pos), (Some(zp), Some(vp)) if zp < vp)
            {
                victim_fail_run(order)
            } else {
                victim_pass_run(order)
            }
        });
        let probe_multi =
            measure_order_dependence(&exec_multi, &plan_multi, sig.as_ref(), &[], &[], 3).unwrap();
        assert!(probe_multi.order_dependent);
        assert_eq!(probe_multi.polluter.as_deref(), Some(A));
        assert!(probe_multi
            .runs
            .iter()
            .filter(|r| r.purpose != "recorded")
            .all(|r| !r.order.iter().any(|t| t == after)));

        // 4. WholeClass `[ExampleTest#m1, A, ExampleTest#m2]` where `fo != [A, ExampleTest#m1, ExampleTest#m2]`
        //    also executes `[A, ExampleTest#m1, ExampleTest#m2]` explicitly instead of shortcutting.
        let m1 = "com.example.ExampleTest#m1";
        let m2 = "com.example.ExampleTest#m2";
        let mut plan_wc = build_launch_plan(&cap, &cap_path).unwrap();
        plan_wc.target = "com.example.ExampleTest".to_string();
        plan_wc.test_order = vec![m1.to_string(), A.to_string(), m2.to_string()];
        let wc_fail = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            order: plan_wc.test_order.clone(),
            runner_started: Some(true),
            tests_executed: Some(3),
            passed_tests: vec![A.to_string(), m1.to_string()],
            failed_tests: vec![UninstrumentedTestFailure {
                test_id: "com.example.ExampleTest".to_string(),
                failure_class: Some("java.lang.AssertionError".to_string()),
                message: Some("stale read".to_string()),
                stack_excerpt: VICTIM_FAILURE.to_string(),
            }],
            ..Default::default()
        };
        let wc_recorded = vec![wc_fail.clone(), wc_fail.clone(), wc_fail];
        let exec_wc = ScriptedExecutor::new(move |order| {
            let m1_pos = order.iter().position(|t| t == m1);
            let a_pos = order.iter().position(|t| t == A);
            let m2_pos = order.iter().position(|t| t == m2);
            if matches!((m1_pos, a_pos, m2_pos), (Some(i1), Some(ia), Some(i2)) if i1 < ia && ia < i2)
            {
                UninstrumentedRunResult {
                    passed: false,
                    exit_code: Some(1),
                    order: order.to_vec(),
                    runner_started: Some(true),
                    tests_executed: Some(order.len()),
                    passed_tests: vec![A.to_string(), m1.to_string()],
                    failed_tests: vec![UninstrumentedTestFailure {
                        test_id: "com.example.ExampleTest".to_string(),
                        failure_class: Some("java.lang.AssertionError".to_string()),
                        message: Some("stale read".to_string()),
                        stack_excerpt: VICTIM_FAILURE.to_string(),
                    }],
                    ..Default::default()
                }
            } else {
                victim_pass_run(order)
            }
        });
        let probe_wc =
            measure_order_dependence(&exec_wc, &plan_wc, sig.as_ref(), &wc_recorded, &[], 3)
                .unwrap();
        assert!(probe_wc.order_dependent);
        assert_eq!(probe_wc.polluter, None);
        assert!(probe_wc.runs.iter().any(|r| {
            r.purpose == "pair"
                && r.order == vec![A.to_string(), m1.to_string(), m2.to_string()]
                && r.victim_outcome == VictimOutcome::Passed
        }));
    }

    #[test]
    fn af_rust_01_process_output_fallback_blocked_in_multi_test_runs_and_allowed_when_isolated() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let sig = extract_expected_signature_from_capsule(&cap).expect("capsule signature");

        // 1. Multi-test run `[A, VICTIM]` where `A` passed and logged the capsule failure text
        //    to stdout/stderr, while `VICTIM` failed with matching `failure_class` but no message
        //    or stack_excerpt: process-wide stdout/stderr must NOT supply missing assertion/frames.
        let mut multi_run = victim_pass_run(&[A.to_string(), VICTIM.to_string()]);
        multi_run.passed = false;
        multi_run.exit_code = Some(1);
        multi_run.passed_tests.retain(|t| t != VICTIM);
        multi_run.failed_tests.push(UninstrumentedTestFailure {
            test_id: VICTIM.to_string(),
            failure_class: Some("java.lang.AssertionError".to_string()),
            message: None,
            stack_excerpt: String::new(),
        });
        multi_run.stdout = format!("INFO {A} caught and logged: {VICTIM_FAILURE}");
        multi_run.stderr = format!("WARN {A} stderr: {VICTIM_FAILURE}");
        assert_eq!(
            classify_victim_outcome(&multi_run, VICTIM, Some(&sig)),
            VictimOutcome::FailedUnmatched
        );

        // 2. Multi-test class-level run `[ExampleTest]` where one method passed and another failed
        //    with empty stack_excerpt also blocks process-wide stdout/stderr fallback.
        let cls = "com.example.RaceTest";
        let mut class_multi = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            order: vec![cls.to_string()],
            runner_started: Some(true),
            tests_executed: Some(2),
            passed_tests: vec!["com.example.RaceTest#unrelatedPass".to_string()],
            failed_tests: vec![UninstrumentedTestFailure {
                test_id: VICTIM.to_string(),
                failure_class: Some("java.lang.AssertionError".to_string()),
                message: None,
                stack_excerpt: String::new(),
            }],
            stdout: VICTIM_FAILURE.to_string(),
            ..Default::default()
        };
        assert_eq!(
            classify_victim_outcome(&class_multi, cls, Some(&sig)),
            VictimOutcome::FailedUnmatched
        );

        // 3. Even when `passed_tests` is empty, a multi-test `order` (`[A, VICTIM]`) or empty
        //    `order` (`[]`) does not have unambiguous single-test ownership.
        let mut multi_no_pass = multi_run.clone();
        multi_no_pass.passed_tests.clear();
        multi_no_pass.tests_executed = Some(1);
        assert_eq!(
            classify_victim_outcome(&multi_no_pass, VICTIM, Some(&sig)),
            VictimOutcome::FailedUnmatched
        );
        class_multi.order.clear();
        class_multi.passed_tests.clear();
        class_multi.tests_executed = Some(1);
        assert_eq!(
            classify_victim_outcome(&class_multi, VICTIM, Some(&sig)),
            VictimOutcome::FailedUnmatched
        );

        // 4. Single-test isolated run `[VICTIM]` with empty stack_excerpt DOES allow stdout/stderr
        //    fallback when ownership is unambiguously the victim's.
        let mut iso_run = victim_pass_run(&[VICTIM.to_string()]);
        iso_run.passed = false;
        iso_run.exit_code = Some(1);
        iso_run.passed_tests.clear();
        iso_run.failed_tests.push(UninstrumentedTestFailure {
            test_id: VICTIM.to_string(),
            failure_class: Some("java.lang.AssertionError".to_string()),
            message: None,
            stack_excerpt: String::new(),
        });
        iso_run.stderr = VICTIM_FAILURE.to_string();
        assert_eq!(
            classify_victim_outcome(&iso_run, VICTIM, Some(&sig)),
            VictimOutcome::FailedMatching
        );

        // 5. End-to-end Stage 2 with multi-test runs must report Inconclusive (not matching).
        let cfg = repro_cfg(dir.path(), cap_path);
        let exec = ScriptedExecutor::new(move |_| multi_run.clone());
        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        assert!(
            matches!(report.verdict, ReproVerdict::Inconclusive { .. }),
            "expected Inconclusive, got {:?}",
            report.verdict
        );
        assert_eq!(report.signature_matched_runs, 0);
        assert_eq!(report.unmatched_failures, 3);
    }

    #[test]
    fn af_rust_02_class_level_victim_evaluates_all_attributed_failures_and_preserves_ambiguity() {
        let dir = tempdir().unwrap();
        let (mut cap, cap_path) = sample_capsule(dir.path());
        let cls = "com.example.RaceTest";
        let m_unrelated = "com.example.RaceTest#unrelatedFail";
        let m_race = "com.example.RaceTest#testRace";
        let m_race_two = "com.example.RaceTest#testRaceTwo";
        let sig = extract_expected_signature_from_capsule(&cap).expect("capsule signature");

        let unrelated_failure = UninstrumentedTestFailure {
            test_id: m_unrelated.to_string(),
            failure_class: Some("java.lang.NullPointerException".to_string()),
            message: Some("unrelated npe".to_string()),
            stack_excerpt:
                "java.lang.NullPointerException: unrelated npe\n\tat com.example.RaceTest.unrelatedFail(RaceTest.java:12)"
                    .to_string(),
        };
        let matching_failure = UninstrumentedTestFailure {
            test_id: m_race.to_string(),
            failure_class: Some("java.lang.AssertionError".to_string()),
            message: Some("stale read".to_string()),
            stack_excerpt: VICTIM_FAILURE.to_string(),
        };

        // 1. When an unrelated failing method appears BEFORE the matching method in `failed_tests`,
        //    `classify_victim_outcome` evaluates all victim failures and returns `FailedMatching`.
        let run_multi_methods = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            order: vec![A.to_string(), m_unrelated.to_string(), m_race.to_string()],
            runner_started: Some(true),
            tests_executed: Some(3),
            passed_tests: vec![A.to_string()],
            failed_tests: vec![unrelated_failure.clone(), matching_failure.clone()],
            ..Default::default()
        };
        assert_eq!(
            classify_victim_outcome(&run_multi_methods, cls, Some(&sig)),
            VictimOutcome::FailedMatching
        );

        // 2. When NO attributed method matches the expected signature, still returns `FailedUnmatched`.
        let other_sig = ExpectedSignature::from_exprs(&["IllegalStateException".to_string()]);
        assert_eq!(
            classify_victim_outcome(&run_multi_methods, cls, Some(&other_sig)),
            VictimOutcome::FailedUnmatched
        );

        // 3. Isolation scope resolves to the single matching concrete method (`testRace`), NOT
        //    `unrelatedFail`, while two matching methods remain `Ambiguous`.
        let scope_single = resolve_victim_isolation(
            cls,
            &run_multi_methods.order,
            std::slice::from_ref(&run_multi_methods),
            Some(&sig),
        );
        assert_eq!(
            scope_single,
            VictimIsolationScope::Concrete {
                oracle_victim: m_race.to_string(),
                isolated_order: vec![m_race.to_string()],
            }
        );

        let mut run_two_matching = run_multi_methods.clone();
        run_two_matching.order.push(m_race_two.to_string());
        run_two_matching.failed_tests.push(UninstrumentedTestFailure {
            test_id: m_race_two.to_string(),
            failure_class: Some("java.lang.AssertionError".to_string()),
            message: Some("stale read".to_string()),
            stack_excerpt: VICTIM_FAILURE.to_string(),
        });
        let scope_ambig = resolve_victim_isolation(
            cls,
            &run_two_matching.order,
            std::slice::from_ref(&run_two_matching),
            Some(&sig),
        );
        assert_eq!(
            scope_ambig,
            VictimIsolationScope::Ambiguous {
                failing_ids: vec![m_race.to_string(), m_race_two.to_string()],
            }
        );

        // 4. End-to-end order dependence proof isolates `testRace` despite `unrelatedFail` failing
        //    first in `failed_tests` on the polluted order.
        cap.test_runs = vec![
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some("com.example.AlphaTest".to_string()),
                method_name: "testOk".to_string(),
                outcome: "PASSED".to_string(),
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 0,
                ..Default::default()
            },
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some(cls.to_string()),
                method_name: "unrelatedFail".to_string(),
                outcome: "PASSED".to_string(),
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 1,
                ..Default::default()
            },
            CapsuleTestRun {
                task_path: ":test".to_string(),
                class_name: Some(cls.to_string()),
                method_name: "testRace".to_string(),
                outcome: "FAILED".to_string(),
                failure_message: Some("java.lang.AssertionError: stale read".to_string()),
                exception_chain: vec![CapsuleExceptionEntry {
                    r#type: Some("java.lang.AssertionError".to_string()),
                    message: Some("stale read".to_string()),
                }],
                fork: Some("Gradle Test Executor 0".to_string()),
                order: 2,
                ..Default::default()
            },
        ];
        cap.failures = vec![CapsuleFailure {
            task_path: ":test".to_string(),
            kind: "test_failure".to_string(),
            summary: Some("java.lang.AssertionError: stale read".to_string()),
            class_name: Some(cls.to_string()),
            method_name: None,
            fork: Some("Gradle Test Executor 0".to_string()),
            exception_chain: vec![CapsuleExceptionEntry {
                r#type: Some("java.lang.AssertionError".to_string()),
                message: Some("stale read".to_string()),
            }],
        }];
        let plan = build_launch_plan(&cap, &cap_path).unwrap();
        let exec = ScriptedExecutor::new(move |order| {
            let a_pos = order.iter().position(|t| t == A);
            let r_pos = order.iter().position(|t| t == m_race);
            let mut r = victim_pass_run(order);
            if order.iter().any(|t| t == m_unrelated) {
                r.passed = false;
                r.exit_code = Some(1);
                r.passed_tests.retain(|t| t != m_unrelated);
                r.failed_tests.push(unrelated_failure.clone());
            }
            if matches!((a_pos, r_pos), (Some(ap), Some(rp)) if ap < rp) {
                r.passed = false;
                r.exit_code = Some(1);
                r.passed_tests.retain(|t| t != m_race);
                r.failed_tests.push(matching_failure.clone());
            }
            r
        });
        let stage2 = vec![
            exec.run_uninstrumented(&plan).unwrap(),
            exec.run_uninstrumented(&plan).unwrap(),
            exec.run_uninstrumented(&plan).unwrap(),
        ];
        let probe =
            measure_order_dependence(&exec, &plan, Some(&sig), &stage2, &[], 3).unwrap();
        assert!(probe.order_dependent, "expected order dependence: {probe:?}");
        assert_eq!(probe.polluter.as_deref(), Some(A));
        assert!(probe
            .runs
            .iter()
            .filter(|r| r.purpose == "isolated")
            .all(|r| r.order == vec![m_race.to_string()]));
    }
}
