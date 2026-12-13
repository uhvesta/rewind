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

/// Outcome of a single uninstrumented test rerun (Stage 2).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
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
}

/// Outcome of test-order isolation / shuffle probing (Stage 3).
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
}

/// Schema version identifier for `ReproReport` (`rewind-repro/v1`).
pub const REPRO_SCHEMA_VERSION: &str = "rewind-repro/v1";

fn default_repro_schema_version() -> String {
    REPRO_SCHEMA_VERSION.to_string()
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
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
pub trait ReproExecutor {
    fn run_uninstrumented(&self, plan: &ReproLaunchPlan) -> Result<UninstrumentedRunResult>;
    fn run_order_probes(&self, plan: &ReproLaunchPlan, order_seeds: u64)
        -> Result<OrderProbeResult>;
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
        .or_else(|| capsule.test_launches.first())
}

/// Reconstruct the exact JVM test launch plan from `capsule.test_launches` and `capsule.test_runs`.
///
/// Preserves the recorded test execution order up to and including the failing test on the
/// failing fork, and strips redacted `sha256:` `-D` JVM arguments and system properties.
pub fn build_launch_plan(capsule: &CapsuleV1, capsule_path: &Path) -> Result<ReproLaunchPlan> {
    if capsule.test_launches.is_empty() {
        bail!(
            "capsule '{}' has no testLaunches to reconstruct a test command",
            capsule_path.display()
        );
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

    let task_path = failing_run
        .map(|r| r.task_path.clone())
        .or_else(|| fallback_failure.map(|f| f.task_path.clone()))
        .or_else(|| capsule.test_launches.first().map(|l| l.task_path.clone()))
        .unwrap_or_else(|| ":test".to_string());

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

    let launch = select_launch_for_task(capsule, &task_path)
        .expect("checked test_launches non-empty above");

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

fn normalize_stack_frame(frame: &str) -> String {
    frame.trim().trim_start_matches("at ").trim().to_string()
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
        if op.order_dependent && op.shuffled_failures > 0 {
            if matches_expected_signature_text(sig, &op.detail) {
                matched += op.shuffled_failures;
            } else {
                unmatched += op.shuffled_failures;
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
    // Otherwise parse `path/to/File.ext:42`.
    let (file, line_str) = trimmed.rsplit_once(':')?;
    let line = line_str.trim().parse::<u32>().ok()?;
    if file.trim().is_empty() || line == 0 {
        return None;
    }
    Some((file.trim().to_string(), line))
}

fn parse_flipped_event_site(text: &str) -> Option<(Option<String>, String, u32)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Support common `T0@File.java:42(op)` or `File.java:42` formats.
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
    const PREFIXES: &[&str] = &[
        "java.",
        "javax.",
        "sun.",
        "jdk.",
        "org.junit.",
        "org.gradle.",
        "worker.org.gradle.",
        "org.opentest4j.",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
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
) -> Vec<CulpritRange> {
    let mut proven_raw: Vec<CulpritRange> = Vec::new();
    let conflicts_by_res = collect_conflicting_resource_events(failing_events);

    if let Some(p) = proof {
        if p.verdict.is_proven() {
            let deciding_step = p
                .pivot
                .as_ref()
                .map(|pv| pv.step)
                .or_else(|| p.fail_twin.as_ref().and_then(|ft| ft.failure.as_ref()?.step));
            let proven_res = p
                .flipped_order
                .as_ref()
                .map(|f| f.shared_resource.as_str())
                .filter(|s| !s.is_empty());

            if let Some(ref pv) = p.pivot {
                if let Some((file, line)) = parse_file_and_line(&pv.pass_loc) {
                    proven_raw.push(CulpritRange {
                        file,
                        start_line: line,
                        end_line: line,
                        thread: (!pv.pass_tid.is_empty()).then(|| pv.pass_tid.clone()),
                        role: "pivot_pass".to_string(),
                        resource: proven_res.map(str::to_string),
                        step: Some(pv.step),
                        proven: true,
                        label: "proven".to_string(),
                        rank: None,
                        detail: format!(
                            "Passing twin chose {} at step {} ({})",
                            pv.pass_tid, pv.step, pv.pass_op
                        ),
                    });
                }
                if let Some((file, line)) = parse_file_and_line(&pv.fail_loc) {
                    proven_raw.push(CulpritRange {
                        file,
                        start_line: line,
                        end_line: line,
                        thread: (!pv.fail_tid.is_empty()).then(|| pv.fail_tid.clone()),
                        role: "pivot_fail".to_string(),
                        resource: proven_res.map(str::to_string),
                        step: Some(pv.step),
                        proven: true,
                        label: "proven".to_string(),
                        rank: None,
                        detail: format!(
                            "Failing twin chose {} at step {} ({})",
                            pv.fail_tid, pv.step, pv.fail_op
                        ),
                    });
                }
            }

            if let Some(ref flipped) = p.flipped_order {
                for (role, txt) in [
                    ("flipped_first", &flipped.first_event),
                    ("flipped_second", &flipped.second_event),
                ] {
                    if let Some((thread, file, line)) = parse_flipped_event_site(txt) {
                        proven_raw.push(CulpritRange {
                            file,
                            start_line: line,
                            end_line: line,
                            thread,
                            role: role.to_string(),
                            resource: (!flipped.shared_resource.is_empty())
                                .then(|| flipped.shared_resource.clone()),
                            step: deciding_step,
                            proven: true,
                            label: "proven".to_string(),
                            rank: None,
                            detail: format!(
                                "Inverted ordering on '{}' ({txt})",
                                flipped.shared_resource
                            ),
                        });
                    }
                }

                if let Some(ev_list) = conflicts_by_res.get(&flipped.shared_resource) {
                    for ev in ev_list {
                        if let Some((file, line)) = parse_file_and_line(&ev.loc) {
                            proven_raw.push(CulpritRange {
                                file,
                                start_line: line,
                                end_line: line,
                                thread: (!ev.tid.is_empty()).then(|| ev.tid.clone()),
                                role: "proven_conflict".to_string(),
                                resource: Some(ev.res.clone()),
                                step: Some(ev.step),
                                proven: true,
                                label: "proven".to_string(),
                                rank: None,
                                detail: format!(
                                    "Conflicting {} on '{}' by {} at step {}",
                                    ev.kind, ev.res, ev.tid, ev.step
                                ),
                            });
                        }
                    }
                }
            } else if let Some(ds) = deciding_step {
                // When flipped_order is absent, attribute conflicting accesses near deciding_step.
                let pivot_threads: BTreeSet<&str> = p
                    .pivot
                    .iter()
                    .flat_map(|pv| [pv.pass_tid.as_str(), pv.fail_tid.as_str()])
                    .filter(|t| !t.is_empty())
                    .collect();
                for (res, ev_list) in &conflicts_by_res {
                    let touches_pivot_thread = ev_list.iter().any(|ev| {
                        pivot_threads.is_empty()
                            || pivot_threads.contains(ev.tid.as_str())
                            || ev.step.abs_diff(ds) <= 8
                    });
                    if !touches_pivot_thread {
                        continue;
                    }
                    for ev in ev_list {
                        if let Some((file, line)) = parse_file_and_line(&ev.loc) {
                            proven_raw.push(CulpritRange {
                                file,
                                start_line: line,
                                end_line: line,
                                thread: (!ev.tid.is_empty()).then(|| ev.tid.clone()),
                                role: "proven_conflict".to_string(),
                                resource: Some(res.clone()),
                                step: Some(ev.step),
                                proven: true,
                                label: "proven".to_string(),
                                rank: None,
                                detail: format!(
                                    "Conflicting {} on '{}' near deciding step {}",
                                    ev.kind, res, ds
                                ),
                            });
                        }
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

    // 1. Unproved conflicting accesses in failing_events.
    for (res, ev_list) in &conflicts_by_res {
        for ev in ev_list {
            if let Some((file, line)) = parse_file_and_line(&ev.loc) {
                let score = if ev.kind == EventKind::MemWrite { 90 } else { 80 };
                insert_candidate(
                    file,
                    line,
                    (!ev.tid.is_empty()).then(|| ev.tid.clone()),
                    score,
                    "unproved_conflict".to_string(),
                    Some(res.clone()),
                    Some(ev.step),
                    format!("Unproved conflicting {} on '{}'", ev.kind, res),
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
                    push_unique(format!("rewind where {rid} --step {step}"));
                } else {
                    push_unique(format!("rewind where {rid}"));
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
            push_unique(format!("rewind bisect-order --victim {target} -- {tests}"));
            push_unique(format!("rewind check --seeds 200 -- {target}"));
        }
        ReproVerdict::FlakeProven {
            kind: FlakeKind::Time,
        } => {
            if let Some(rid) = failing_run_id {
                push_unique(format!("rewind where {rid}"));
            }
            push_unique(format!(
                "rewind check --clock-chaos --seeds 200 -- {target}"
            ));
        }
        ReproVerdict::FlakeProven {
            kind: FlakeKind::Environment,
        } => {
            push_unique(format!("rewind sweep-env -- {target}"));
            push_unique(format!("rewind verify-inputs --dir {proj_str}"));
        }
        ReproVerdict::DeterministicFailure => {
            if let Some(rid) = failing_run_id {
                push_unique(format!("rewind where {rid}"));
            }
            push_unique(format!("rewind why-failed --dir {proj_str}"));
        }
        ReproVerdict::FlakeSuspected { .. } => {
            if let Some(rid) = failing_run_id {
                push_unique(format!("rewind prove {rid}"));
                push_unique(format!("rewind where {rid}"));
            } else {
                push_unique(format!("rewind why-no-repro --target {target}"));
            }
            push_unique(format!("rewind check --seeds 200 -- {target}"));
        }
        ReproVerdict::Infrastructure { .. } => {
            for sig in signatures {
                for c in &sig.next_commands {
                    push_unique(c.clone());
                }
            }
            push_unique(format!("rewind why-failed --dir {proj_str}"));
        }
        ReproVerdict::Inconclusive { .. } => {
            push_unique(format!("rewind why-no-repro --target {target}"));
            push_unique(format!("rewind check --seeds 200 -- {target}"));
            push_unique(format!("rewind why-failed --dir {proj_str}"));
        }
    }

    cmds
}

fn map_proof_to_verdict(proof: &CausalProof) -> ReproVerdict {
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
            let bisect_cmd = format!("rewind bisect-tasks --dir {}", cfg.project_dir.display());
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

    stages.push(ReproStageRecord {
        stage: 1,
        name: "capsule_signature_classify".to_string(),
        status: "ok".to_string(),
        detail: format!("Matched {} non-infra signature(s)", signatures.len()),
    });

    let plan = build_launch_plan(capsule, &cfg.capsule_path)?;

    // Stage 2: Rerun exact test launch & test order `deterministic_reruns` times without instrumentation.
    let reruns = if cfg.deterministic_reruns == 0 {
        3
    } else {
        cfg.deterministic_reruns
    };
    let mut uninstrumented_runs = Vec::with_capacity(reruns);
    for _ in 0..reruns {
        uninstrumented_runs.push(executor.run_uninstrumented(&plan)?);
    }
    let uninstrumented_failures = uninstrumented_runs.iter().filter(|r| !r.passed).count();
    let partial_uninstrumented_failure =
        uninstrumented_failures > 0 && uninstrumented_failures < uninstrumented_runs.len();

    if uninstrumented_failures == uninstrumented_runs.len() {
        let mut order_probe = None;
        if plan.test_order.len() > 1 {
            let mut isolated = plan.clone();
            isolated.test_order = vec![plan.target.clone()];
            if executor.run_uninstrumented(&isolated)?.passed {
                order_probe = Some(OrderProbeResult {
                    order_dependent: true,
                    isolated_passed: Some(true),
                    detail: "Victim passed alone after repeated failures in recorded order".into(),
                    ..Default::default()
                });
            }
        }
        stages.push(ReproStageRecord {
            stage: 2,
            name: "deterministic_reruns".to_string(),
            status: if order_probe.is_some() {
                "order_dependent"
            } else {
                "deterministic_failure"
            }
            .to_string(),
            detail: format!("{uninstrumented_failures}/{reruns} uninstrumented reruns failed"),
        });
        let verdict = if order_probe.is_some() {
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Order,
            }
        } else {
            ReproVerdict::DeterministicFailure
        };
        let culprit_ranges = compute_culprit_ranges(capsule, sketch.as_ref(), None, &[]);
        let next_commands = build_next_commands(
            &verdict,
            &plan.target,
            &cfg.project_dir,
            None,
            None,
            &signatures,
            &plan.test_order,
        );
        let (signature_matched_runs, unmatched_failures) = evaluate_signature_counts(
            effective_signature.as_ref(),
            &uninstrumented_runs,
            order_probe.as_ref(),
            None,
            None,
            executor,
            &cfg.store_dir,
        );
        return Ok(ReproReport {
            schema_version: REPRO_SCHEMA_VERSION.to_string(),
            verdict,
            target: plan.target.clone(),
            capsule_path: cfg.capsule_path.clone(),
            env_mismatches,
            signatures,
            launch_plan: Some(plan),
            stages,
            uninstrumented_runs,
            order_probe,
            guided_outcome: None,
            proof: None,
            failing_run_id: None,
            culprit_ranges,
            next_commands,
            expected_signature: effective_signature,
            signature_matched_runs,
            unmatched_failures,
        });
    }

    stages.push(ReproStageRecord {
        stage: 2,
        name: "deterministic_reruns".to_string(),
        status: if partial_uninstrumented_failure {
            "intermittent".to_string()
        } else {
            "all_passed".to_string()
        },
        detail: format!("{uninstrumented_failures}/{reruns} uninstrumented reruns failed"),
    });

    // Stage 3: Order probes, then sketch-guided schedule exploration.
    let order_seeds = if cfg.order_seeds == 0 { 3 } else { cfg.order_seeds };
    let order_probe = executor.run_order_probes(&plan, order_seeds)?;
    if order_probe.order_dependent {
        stages.push(ReproStageRecord {
            stage: 3,
            name: "order_and_guided_search".to_string(),
            status: "order_dependent".to_string(),
            detail: order_probe.detail.clone(),
        });
        let verdict = ReproVerdict::FlakeProven {
            kind: FlakeKind::Order,
        };
        let culprit_ranges = compute_culprit_ranges(capsule, sketch.as_ref(), None, &[]);
        let next_commands = build_next_commands(
            &verdict,
            &plan.target,
            &cfg.project_dir,
            None,
            None,
            &signatures,
            &plan.test_order,
        );
        let (signature_matched_runs, unmatched_failures) = evaluate_signature_counts(
            effective_signature.as_ref(),
            &uninstrumented_runs,
            Some(&order_probe),
            None,
            None,
            executor,
            &cfg.store_dir,
        );
        return Ok(ReproReport {
            schema_version: REPRO_SCHEMA_VERSION.to_string(),
            verdict,
            target: plan.target.clone(),
            capsule_path: cfg.capsule_path.clone(),
            env_mismatches,
            signatures,
            launch_plan: Some(plan),
            stages,
            uninstrumented_runs,
            order_probe: Some(order_probe),
            guided_outcome: None,
            proof: None,
            failing_run_id: None,
            culprit_ranges,
            next_commands,
            expected_signature: effective_signature,
            signature_matched_runs,
            unmatched_failures,
        });
    }

    let seeds = if cfg.seeds == 0 { 200 } else { cfg.seeds };
    let guided_outcome =
        executor.run_guided_check(&plan, sketch.as_ref(), seeds, cfg.jobs)?;

    if guided_outcome.failed == 0 || guided_outcome.failing_run_ids.is_empty() {
        stages.push(ReproStageRecord {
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
        let verdict = if partial_uninstrumented_failure {
            ReproVerdict::FlakeSuspected {
                reason: format!(
                    "Uninstrumented reruns failed {uninstrumented_failures}/{reruns} times, but {seeds} instrumented schedule(s) did not reproduce the failure.{env_suffix}"
                ),
            }
        } else {
            ReproVerdict::Inconclusive {
                reason: format!(
                    "Failure did not reproduce across {reruns} uninstrumented rerun(s), {order_seeds} order probe(s), or {} guided schedule(s).{env_suffix}",
                    guided_outcome.total_schedules
                ),
            }
        };
        let culprit_ranges = compute_culprit_ranges(capsule, sketch.as_ref(), None, &[]);
        let next_commands = build_next_commands(
            &verdict,
            &plan.target,
            &cfg.project_dir,
            None,
            None,
            &signatures,
            &plan.test_order,
        );
        let (signature_matched_runs, unmatched_failures) = evaluate_signature_counts(
            effective_signature.as_ref(),
            &uninstrumented_runs,
            Some(&order_probe),
            Some(&guided_outcome),
            None,
            executor,
            &cfg.store_dir,
        );
        return Ok(ReproReport {
            schema_version: REPRO_SCHEMA_VERSION.to_string(),
            verdict,
            target: plan.target.clone(),
            capsule_path: cfg.capsule_path.clone(),
            env_mismatches,
            signatures,
            launch_plan: Some(plan),
            stages,
            uninstrumented_runs,
            order_probe: Some(order_probe),
            guided_outcome: Some(guided_outcome),
            proof: None,
            failing_run_id: None,
            culprit_ranges,
            next_commands,
            expected_signature: effective_signature,
            signature_matched_runs,
            unmatched_failures,
        });
    }

    let failing_run_id = guided_outcome.failing_run_ids[0].clone();
    stages.push(ReproStageRecord {
        stage: 3,
        name: "order_and_guided_search".to_string(),
        status: "reproduced".to_string(),
        detail: format!(
            "Reproduced {} failure(s) out of {} schedule(s); primary failing_run_id={}",
            guided_outcome.failed, guided_outcome.total_schedules, failing_run_id
        ),
    });

    // Stage 4: Run counterfactual causal proof on the failing run and map ProofVerdict.
    let proof = executor.run_prove(&plan, &failing_run_id)?;
    let verdict = map_proof_to_verdict(&proof);
    stages.push(ReproStageRecord {
        stage: 4,
        name: "causal_proof".to_string(),
        status: proof.verdict.as_str().to_string(),
        detail: proof.explanation.clone(),
    });

    // Stage 5: Compute proven culprit ranges + ranked unproven candidates.
    let failing_events = executor.load_run_events(&failing_run_id);
    let culprit_ranges =
        compute_culprit_ranges(capsule, sketch.as_ref(), Some(&proof), &failing_events);
    stages.push(ReproStageRecord {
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

    let next_commands = build_next_commands(
        &verdict,
        &plan.target,
        &cfg.project_dir,
        Some(&failing_run_id),
        Some(&proof),
        &signatures,
        &plan.test_order,
    );

    let (signature_matched_runs, unmatched_failures) = evaluate_signature_counts(
        effective_signature.as_ref(),
        &uninstrumented_runs,
        Some(&order_probe),
        Some(&guided_outcome),
        Some(&proof),
        executor,
        &cfg.store_dir,
    );

    Ok(ReproReport {
        schema_version: REPRO_SCHEMA_VERSION.to_string(),
        verdict,
        target: plan.target.clone(),
        capsule_path: cfg.capsule_path.clone(),
        env_mismatches,
        signatures,
        launch_plan: Some(plan),
        stages,
        uninstrumented_runs,
        order_probe: Some(order_probe),
        guided_outcome: Some(guided_outcome),
        proof: Some(proof),
        failing_run_id: Some(failing_run_id),
        culprit_ranges,
        next_commands,
        expected_signature: effective_signature,
        signature_matched_runs,
        unmatched_failures,
    })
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
        order_probe: OrderProbeResult,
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
                }))
        }

        fn run_order_probes(
            &self,
            _plan: &ReproLaunchPlan,
            _order_seeds: u64,
        ) -> Result<OrderProbeResult> {
            Ok(self.order_probe.clone())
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
            order_probe: OrderProbeResult {
                order_dependent: false,
                isolated_passed: None,
                shuffled_failures: 0,
                shuffled_passes: 0,
                polluter: None,
                detail: String::new(),
            },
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
        assert!(report.next_commands.iter().any(|c| c.contains("why-failed")));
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
            order_probe: OrderProbeResult {
                order_dependent: false,
                isolated_passed: None,
                shuffled_failures: 0,
                shuffled_passes: 0,
                polluter: None,
                detail: String::new(),
            },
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
            .any(|c| c.contains("bisect-tasks")));
    }

    #[test]
    fn stage2_consistent_failures_emit_deterministic_failure() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let fail_res = UninstrumentedRunResult {
            passed: false,
            exit_code: Some(1),
            stdout: String::new(),
            stderr: "AssertionError".to_string(),
            duration_ms: 20,
        };
        let exec = MockExecutor {
            uninstrumented: RefCell::new(VecDeque::from(vec![
                fail_res.clone(),
                fail_res.clone(),
                fail_res.clone(),
                fail_res,
            ])),
            order_probe: OrderProbeResult {
                order_dependent: false,
                isolated_passed: None,
                shuffled_failures: 0,
                shuffled_passes: 0,
                polluter: None,
                detail: String::new(),
            },
            guided: GuidedCheckOutcome::default(),
            proof: None,
            events_by_run: BTreeMap::new(),
        };
        let cfg = ReproConfig {
            project_dir: dir.path().to_path_buf(),
            capsule_path: cap_path,
            deterministic_reruns: 3,
            ..Default::default()
        };
        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();

        assert_eq!(report.verdict, ReproVerdict::DeterministicFailure);
        assert_eq!(report.uninstrumented_runs.len(), 3);
        assert!(report.order_probe.is_none());
        exec.uninstrumented
            .borrow_mut()
            .extend(report.uninstrumented_runs.clone());
        let victim =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();
        assert_eq!(
            victim.verdict,
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Order
            }
        );
        assert!(victim.next_commands.iter().all(|c| !c.contains("--target")));
        assert!(report
            .culprit_ranges
            .iter()
            .any(|c| c.file == "RaceTest.java" && c.start_line == 88 && !c.proven));
    }

    #[test]
    fn stage3_order_dependent_emits_flake_proven_order() {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());
        let exec = MockExecutor {
            uninstrumented: RefCell::new(VecDeque::new()),
            order_probe: OrderProbeResult {
                order_dependent: true,
                isolated_passed: Some(true),
                shuffled_failures: 2,
                shuffled_passes: 1,
                polluter: Some("com.example.AlphaTest#testOk".to_string()),
                detail: "Isolated pass, failed after AlphaTest".to_string(),
            },
            guided: GuidedCheckOutcome::default(),
            proof: None,
            events_by_run: BTreeMap::new(),
        };
        let cfg = ReproConfig {
            project_dir: dir.path().to_path_buf(),
            capsule_path: cap_path,
            deterministic_reruns: 2,
            ..Default::default()
        };
        let report =
            execute_repro_with_local_env(&cap, &cfg, &matching_local_env(), true, &exec).unwrap();

        assert_eq!(
            report.verdict,
            ReproVerdict::FlakeProven {
                kind: FlakeKind::Order
            }
        );
        assert!(report
            .next_commands
            .iter()
            .any(|c| c.contains("bisect-order")));
    }

    #[test]
    fn stage3_no_repro_reports_flake_suspected_on_partial_fail_or_inconclusive_with_env_mismatches()
    {
        let dir = tempdir().unwrap();
        let (cap, cap_path) = sample_capsule(dir.path());

        // Partial uninstrumented failure + 0 guided failures -> FlakeSuspected
        let exec_partial = MockExecutor {
            uninstrumented: RefCell::new(VecDeque::from(vec![
                UninstrumentedRunResult {
                    passed: false,
                    exit_code: Some(1),
                    stdout: String::new(),
                    stderr: String::new(),
                    duration_ms: 10,
                },
                UninstrumentedRunResult {
                    passed: true,
                    exit_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                    duration_ms: 10,
                },
            ])),
            order_probe: OrderProbeResult {
                order_dependent: false,
                isolated_passed: Some(true),
                shuffled_failures: 0,
                shuffled_passes: 3,
                polluter: None,
                detail: "no order dependency".to_string(),
            },
            guided: GuidedCheckOutcome {
                total_schedules: 20,
                passed: 20,
                failed: 0,
                failing_run_ids: vec![],
                outcome_breakdown: OutcomeBreakdown {
                    target_pass: 20,
                    ..Default::default()
                },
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
            order_probe: exec_partial.order_probe.clone(),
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
            .any(|c| c.contains("why-no-repro")));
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
            order_probe: OrderProbeResult {
                order_dependent: false,
                isolated_passed: Some(true),
                shuffled_failures: 0,
                shuffled_passes: 3,
                polluter: None,
                detail: "ok".to_string(),
            },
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
            },
            proof: Some(sample_proof(ProofVerdict::ProvenCausal, None)),
            events_by_run: BTreeMap::from([("fail-1".to_string(), events)]),
        };
        let cfg = ReproConfig {
            project_dir: dir.path().to_path_buf(),
            capsule_path: cap_path,
            deterministic_reruns: 1,
            seeds: 5,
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
            .any(|c| c == "rewind where fail-1 --step 3"));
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
            .any(|c| c.file == "Counter.java" && c.start_line == 14 && c.end_line == 16 && c.thread.as_deref() == Some("T0")));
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
            order_probe: OrderProbeResult {
                order_dependent: false,
                isolated_passed: None,
                shuffled_failures: 0,
                shuffled_passes: 0,
                polluter: None,
                detail: String::new(),
            },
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
            fn run_order_probes(
                &self,
                plan: &ReproLaunchPlan,
                order_seeds: u64,
            ) -> Result<OrderProbeResult> {
                self.inner.run_order_probes(plan, order_seeds)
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
                    },
                    UninstrumentedRunResult {
                        passed: true,
                        exit_code: Some(0),
                        stdout: String::new(),
                        stderr: String::new(),
                        duration_ms: 10,
                    },
                ])),
                order_probe: OrderProbeResult {
                    order_dependent: false,
                    isolated_passed: Some(true),
                    shuffled_failures: 0,
                    shuffled_passes: 3,
                    polluter: None,
                    detail: String::new(),
                },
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
}
