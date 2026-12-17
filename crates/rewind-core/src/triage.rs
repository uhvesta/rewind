use crate::analysis::recommended_verify_seeds;
use crate::log_signatures::{classify_failure_signatures, LogSignatureMatch, SignatureCategory};
use crate::runner::{
    execute_single_run_detailed, infer_concurrent_step_window, RunMode, RunRequest, WorkerAdapter,
};
use crate::schema::{
    classify_outcome, CanonicalEvent, EventKind, OutcomeBreakdown, OutcomeClass, RunRecord,
    RunStatus, RuntimeKind,
};
use crate::store::RunStore;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// Default number of `--test-order-seed` probes for suite-level single-target triage.
pub const DEFAULT_TRIAGE_ORDER_SEEDS: u64 = 3;

/// High-level root-cause bucket produced by `rewind triage`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageCategory {
    OrderDependency,
    Infrastructure,
    EnvironmentFailure,
    HarnessError,
    OutsideManagedBoundary,
    StatisticalHypothesis,
    ConcurrencyOrTiming,
    DeterministicFailure,
    StepBudgetExhausted,
}

impl TriageCategory {
    /// Return the canonical `snake_case` identifier for this triage category.
    pub fn as_str(&self) -> &'static str {
        match self {
            TriageCategory::OrderDependency => "order_dependency",
            TriageCategory::Infrastructure => "infrastructure",
            TriageCategory::EnvironmentFailure => "environment_failure",
            TriageCategory::HarnessError => "harness_error",
            TriageCategory::OutsideManagedBoundary => "outside_managed_boundary",
            TriageCategory::StatisticalHypothesis => "statistical_hypothesis",
            TriageCategory::ConcurrencyOrTiming => "concurrency_or_timing",
            TriageCategory::DeterministicFailure => "deterministic_failure",
            TriageCategory::StepBudgetExhausted => "step_budget_exhausted",
        }
    }
}

impl fmt::Display for TriageCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parameters controlling a live or stored-run triage classification.
#[derive(Clone, Debug)]
pub struct TriageRequest {
    pub base_req: RunRequest,
    pub suite_target: Option<String>,
    pub suite_tests: Vec<String>,
    pub order_seeds: u64,
    pub extra_log_path: Option<PathBuf>,
    pub existing_run_id: Option<String>,
    pub project_dir: PathBuf,
}

impl TriageRequest {
    /// Construct a `TriageRequest` with default `order_seeds = 3` and no optional overrides.
    pub fn new(base_req: RunRequest, project_dir: PathBuf) -> Self {
        Self {
            base_req,
            suite_target: None,
            suite_tests: Vec::new(),
            order_seeds: DEFAULT_TRIAGE_ORDER_SEEDS,
            extra_log_path: None,
            existing_run_id: None,
            project_dir,
        }
    }
}

/// Structured diagnosis and actionable next commands produced by triage.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TriageReport {
    pub category: TriageCategory,
    pub target: String,
    pub summary: String,
    pub runs_executed: usize,
    pub order_dependent: bool,
    pub zero_steps: bool,
    pub unmanaged_threads_observed: u64,
    pub unmanaged_thread_names: Vec<String>,
    pub isolated_status: Option<RunStatus>,
    pub isolated_run_id: Option<String>,
    pub failing_run_id: Option<String>,
    pub signatures: Vec<LogSignatureMatch>,
    pub recommended_verify_seeds: u64,
    pub diagnostics: Vec<String>,
    pub next_commands: Vec<String>,
}

/// Captured run record, canonical events, and raw log outputs for a single triage observation.
#[derive(Clone, Debug)]
pub struct TriageRunObservation {
    pub record: RunRecord,
    pub events: Vec<CanonicalEvent>,
    pub stdout: String,
    pub stderr: String,
    pub entropy_reads: u64,
}

/// Complete set of observations fed into the pure triage classifier.
#[derive(Clone, Debug)]
pub struct TriageObservations {
    pub target: String,
    pub suite_target: Option<String>,
    pub suite_tests: Vec<String>,
    pub project_dir: PathBuf,
    pub runs_executed: usize,
    pub isolated_run: Option<TriageRunObservation>,
    pub suite_run: Option<TriageRunObservation>,
    pub order_runs: Vec<TriageRunObservation>,
    pub schedule_runs: Vec<TriageRunObservation>,
    pub entropy_runs: Vec<TriageRunObservation>,
    pub extra_log: Option<(String, String)>,
    pub prior_runs: Vec<RunRecord>,
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !item.is_empty() && !vec.contains(&item) {
        vec.push(item);
    }
}

fn failure_summary(rec: &RunRecord) -> String {
    match &rec.failure {
        Some(f) if !f.message.trim().is_empty() => format!("{}: {}", f.kind, f.message.trim()),
        Some(f) => f.kind.clone(),
        None => format!("status={} exit_code={}", rec.status, rec.exit_code),
    }
}

fn contains_ci_any(haystack: &str, needles: &[&str]) -> bool {
    let lower = haystack.to_ascii_lowercase();
    needles.iter().any(|n| lower.contains(n))
}

fn has_state_leak_failure(rec: &RunRecord) -> bool {
    let Some(f) = &rec.failure else {
        return false;
    };
    const PATTERNS: &[&str] = &[
        "state_leak",
        "state leak",
        "static_mutation",
        "static mutation",
        "order_dependent_state_leak",
        "order-dependent",
        "order dependent",
        "test pollution",
    ];
    contains_ci_any(&f.kind, PATTERNS) || contains_ci_any(&f.message, PATTERNS)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VictimAssertionState {
    has_per_test_entries: bool,
    victim_present: bool,
    victim_failed: Option<bool>,
}

/// Inspect per-test `ASSERTION_ENTRY` events (detail = assertion failure class, empty = pass),
/// tracking separately whether per-test entries exist, whether `target` appeared, and whether
/// `target` failed or passed.
fn victim_assertion_state_in_run(run: &TriageRunObservation, target: &str) -> VictimAssertionState {
    let mut has_per_test_entries = false;
    let mut victim_present = false;
    let mut seen_pass = false;
    let mut seen_fail = false;
    for e in run
        .events
        .iter()
        .filter(|e| e.op == "ASSERTION_ENTRY" && !e.res.trim().is_empty())
    {
        has_per_test_entries = true;
        if crate::repro::test_id_matches_victim(&e.res, target) {
            victim_present = true;
            if !e.detail.trim().is_empty() {
                seen_fail = true;
            } else {
                seen_pass = true;
            }
        }
    }
    let victim_failed = if seen_fail {
        Some(true)
    } else if seen_pass {
        Some(false)
    } else {
        None
    };
    VictimAssertionState {
        has_per_test_entries,
        victim_present,
        victim_failed,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SuiteVictimComparison {
    Confirmed,
    Refuted,
    Inconclusive,
}

fn compare_suite_victim_pollution(
    iso_state: Option<VictimAssertionState>,
    suite_state: Option<VictimAssertionState>,
) -> SuiteVictimComparison {
    if iso_state.is_some_and(|s| {
        (s.has_per_test_entries && !s.victim_present)
            || (s.victim_present && s.victim_failed == Some(true))
    }) {
        return SuiteVictimComparison::Inconclusive;
    }
    match suite_state {
        Some(s) if s.victim_present && s.victim_failed == Some(false) => {
            SuiteVictimComparison::Refuted
        }
        Some(s) if s.victim_present && s.victim_failed == Some(true) => {
            SuiteVictimComparison::Confirmed
        }
        _ => SuiteVictimComparison::Inconclusive,
    }
}

fn compare_suite_victim_brittle(
    iso_state: Option<VictimAssertionState>,
    suite_state: Option<VictimAssertionState>,
) -> SuiteVictimComparison {
    if iso_state.is_some_and(|s| {
        (s.has_per_test_entries && !s.victim_present)
            || (s.victim_present && s.victim_failed == Some(false))
    }) {
        return SuiteVictimComparison::Inconclusive;
    }
    match suite_state {
        Some(s) if s.victim_present && s.victim_failed == Some(true) => {
            SuiteVictimComparison::Refuted
        }
        Some(s) if s.victim_present && s.victim_failed == Some(false) => {
            SuiteVictimComparison::Confirmed
        }
        _ => SuiteVictimComparison::Inconclusive,
    }
}

fn suite_failure_attributed_to_victim(
    suite_run: Option<&TriageRunObservation>,
    suite_state: Option<VictimAssertionState>,
) -> bool {
    let Some(suite) = suite_run else {
        return false;
    };
    if classify_outcome(&suite.record) != OutcomeClass::TargetFailure {
        return false;
    }
    suite_state.is_some_and(|s| s.victim_present && s.victim_failed == Some(true))
}

fn is_external_or_network_io_failure(rec: &RunRecord, stdout: &str, stderr: &str) -> bool {
    if rec.fail_on_external_io {
        return true;
    }
    const IO_PATTERNS: &[&str] = &[
        "external_io",
        "external-io",
        "external io",
        "network",
        "socket",
        "connection",
        "connect",
        "econnrefused",
        "urlerror",
        "dns",
        "http",
        "unknownhost",
        "gaierror",
        "timeout",
    ];
    if let Some(f) = &rec.failure {
        if contains_ci_any(&f.kind, IO_PATTERNS) || contains_ci_any(&f.message, IO_PATTERNS) {
            return true;
        }
    }
    contains_ci_any(stdout, IO_PATTERNS) || contains_ci_any(stderr, IO_PATTERNS)
}

fn is_concurrency_failure_kind(kind: &str) -> bool {
    let k = kind.trim().to_ascii_lowercase();
    matches!(
        k.as_str(),
        "race"
            | "data_race"
            | "lock_cycle"
            | "deadlock"
            | "port_leak"
            | "timing_margin"
            | "check_then_act"
            | "fragile_assert"
            | "fragile_assertion"
            | "divergence"
    ) || k.contains("race")
        || k.contains("lock_cycle")
        || k.contains("port_leak")
        || k.contains("timing_margin")
        || k.contains("check_then_act")
        || k.contains("fragile_assert")
}

fn compute_prior_recommended_seeds(target: &str, prior_runs: &[RunRecord]) -> u64 {
    let matching: Vec<RunRecord> = prior_runs
        .iter()
        .filter(|r| r.target == target)
        .cloned()
        .collect();
    let breakdown = OutcomeBreakdown::from_records(&matching);
    recommended_verify_seeds(breakdown.target_failure, breakdown.valid_runs(), 0.95)
}

fn collect_signatures(
    runs: &[&TriageRunObservation],
    extra_log: Option<&(String, String)>,
    project_dir: &Path,
) -> Vec<LogSignatureMatch> {
    let mut owned_texts: Vec<(String, String)> = Vec::new();
    for obs in runs {
        if obs.record.status.is_pass() {
            continue;
        }
        let id = &obs.record.run_id;
        if !obs.stdout.trim().is_empty() {
            owned_texts.push((format!("{id}:stdout.log"), obs.stdout.clone()));
        }
        if !obs.stderr.trim().is_empty() {
            owned_texts.push((format!("{id}:stderr.log"), obs.stderr.clone()));
        }
        if let Some(f) = &obs.record.failure {
            let combined = format!("{}: {}", f.kind, f.message);
            if !combined.trim().is_empty() {
                owned_texts.push((format!("{id}:failure"), combined));
            }
        }
    }
    if let Some((src, text)) = extra_log {
        if !text.trim().is_empty() {
            owned_texts.push((src.clone(), text.clone()));
        }
    }

    let refs: Vec<(&str, &str)> = owned_texts
        .iter()
        .map(|(s, t)| (s.as_str(), t.as_str()))
        .collect();
    classify_failure_signatures(&refs, project_dir)
}

/// A JVM run whose target class could not be loaded during setup (`ClassNotFoundException` /
/// `NoClassDefFoundError` naming the target class): the test never ran because the class is not
/// on the resolved classpath. Shared by `triage`, `check`, and `why-no-repro` so the wording and
/// the remedies cannot drift.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClassNotFoundTarget {
    /// Fully-qualified target class (the part of the target before `#`).
    pub class_name: String,
    /// Exception type reported by the setup blocker.
    pub exception_type: String,
    /// Number of `-cp` entries in the worker command line, when it is visible there.
    pub classpath_entries: Option<usize>,
}

/// Detect a setup-phase class-not-found blocker for the run's own target class.
pub fn class_not_found_target(rec: &RunRecord) -> Option<ClassNotFoundTarget> {
    if rec.runtime != RuntimeKind::Jvm || classify_outcome(rec) != OutcomeClass::TargetNotReached {
        return None;
    }
    let blocker = rec.first_blocker.as_ref()?;
    if !blocker.phase.eq_ignore_ascii_case("setup") {
        return None;
    }
    let exception_type = blocker.exception_type.as_deref()?.trim();
    if !(exception_type.ends_with("ClassNotFoundException")
        || exception_type.ends_with("NoClassDefFoundError"))
    {
        return None;
    }
    let class_name = rec.target.split('#').next().unwrap_or("").trim();
    if class_name.is_empty() {
        return None;
    }
    let names_target = |s: &str| {
        let s = s.trim();
        let s = s.rsplit_once(": ").map_or(s, |(_, tail)| tail).trim();
        s.replace('/', ".") == class_name
    };
    let named = blocker.class_name.as_deref().is_some_and(names_target)
        || names_target(&blocker.message);
    if !named {
        return None;
    }
    let classpath_entries = rec
        .command
        .iter()
        .position(|a| a == "-cp" || a == "-classpath" || a == "--class-path")
        .and_then(|i| rec.command.get(i + 1))
        .filter(|cp| !cp.starts_with('@'))
        .map(|cp| std::env::split_paths(cp).filter(|p| !p.as_os_str().is_empty()).count());
    Some(ClassNotFoundTarget {
        class_name: class_name.to_string(),
        exception_type: exception_type.to_string(),
        classpath_entries,
    })
}

/// Batch form of [`class_not_found_target`]: `Some` only when no run in `records` reached the
/// target as a valid pass/failure and at least one run has the class-not-found setup blocker.
pub fn batch_class_not_found_target(records: &[RunRecord]) -> Option<ClassNotFoundTarget> {
    if OutcomeBreakdown::from_records(records).valid_runs() > 0 {
        return None;
    }
    records.iter().find_map(class_not_found_target)
}

impl ClassNotFoundTarget {
    /// One-line statement of the problem, e.g. for a `hint:` line.
    pub fn hint(&self) -> String {
        let entries = match self.classpath_entries {
            Some(n) => format!("{n} classpath entries; "),
            None => String::new(),
        };
        format!(
            "target class {} is not on the resolved classpath ({entries}{} during setup, the test never ran)",
            self.class_name, self.exception_type
        )
    }

    /// Remedies that fix the classpath, ending with a triage re-run. `target_arg` is the target
    /// as it should appear on a command line (already shell-quoted by the caller if needed).
    pub fn remedies(&self, target_arg: &str, project_dir: &Path) -> Vec<String> {
        let has = |name: &str| project_dir.join(name).is_file();
        let gradle = has("gradlew")
            || ["build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts"]
                .iter()
                .any(|f| has(f));
        let maven = has("pom.xml");
        let cls = &self.class_name;
        let mut out = Vec::new();
        if gradle {
            let gw = if has("gradlew") { "./gradlew" } else { "gradle" };
            out.push(format!("{gw} testClasses (compile the test classes so {cls} exists)"));
        }
        if maven {
            let mvn = if has("mvnw") { "./mvnw" } else { "mvn" };
            out.push(format!("{mvn} test-compile (compile the test classes so {cls} exists)"));
        }
        if !gradle && !maven {
            out.push(format!(
                "Compile the test classes so {cls} exists (e.g. ./gradlew testClasses or mvn test-compile), and check the class name for typos"
            ));
        }
        if gradle || !maven {
            out.push(format!(
                "rewind check --gradle-task :<module>:test -- {target_arg} (multi-project Gradle build: select the module that contains {cls})"
            ));
        }
        out.push(format!(
            "rewind check --cp <classpath> --junit -- {target_arg} (or pass a classpath that contains {cls})"
        ));
        out.push(format!("rewind triage -- {target_arg}"));
        out
    }
}

/// Pure, deterministic triage classifier over captured run observations and logs.
///
/// Classification priority (strict):
/// 1. `HarnessError`
/// 2. `OrderDependency`
/// 3. `Infrastructure`
/// 4. `OutsideManagedBoundary`
/// 5. `ConcurrencyOrTiming` vs `DeterministicFailure`
pub fn classify_triage_observations(obs: &TriageObservations) -> TriageReport {
    let mut all_runs: Vec<&TriageRunObservation> = Vec::new();
    if let Some(iso) = obs.isolated_run.as_ref() {
        all_runs.push(iso);
    }
    if let Some(suite) = obs.suite_run.as_ref() {
        all_runs.push(suite);
    }
    for ord in &obs.order_runs {
        all_runs.push(ord);
    }
    for sched in &obs.schedule_runs {
        all_runs.push(sched);
    }
    for ent in &obs.entropy_runs {
        all_runs.push(ent);
    }

    let zero_steps = all_runs.iter().any(|r| r.record.steps == 0);

    let mut unmanaged_threads_observed = 0u64;
    let mut unmanaged_thread_names: Vec<String> = Vec::new();
    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    for r in &all_runs {
        let mut count = r.record.unmanaged_threads_observed.unwrap_or(0);
        if count == 0 && r.events.iter().any(|ev| ev.kind == EventKind::Unmanaged) {
            count = 1;
        }
        unmanaged_threads_observed = unmanaged_threads_observed.max(count);
        if let Some(names) = &r.record.unmanaged_thread_names {
            for name in names {
                if seen_names.insert(name.clone()) {
                    unmanaged_thread_names.push(name.clone());
                }
            }
        }
    }

    let iso_victim_state = obs
        .isolated_run
        .as_ref()
        .map(|r| victim_assertion_state_in_run(r, &obs.target));
    let suite_victim_state = obs
        .suite_run
        .as_ref()
        .map(|r| victim_assertion_state_in_run(r, &obs.target));
    let suite_fail_attributed =
        suite_failure_attributed_to_victim(obs.suite_run.as_ref(), suite_victim_state);
    let is_excluded_suite_fail = |r: &TriageRunObservation| -> bool {
        obs.suite_run
            .as_ref()
            .is_some_and(|s| std::ptr::eq(r, s))
            && classify_outcome(&r.record) == OutcomeClass::TargetFailure
            && !suite_fail_attributed
    };

    let isolated_status = obs.isolated_run.as_ref().map(|r| r.record.status);
    let isolated_run_id = obs.isolated_run.as_ref().map(|r| r.record.run_id.clone());
    let failing_run_id = all_runs
        .iter()
        .copied()
        .filter(|r| !is_excluded_suite_fail(r))
        .find(|r| classify_outcome(&r.record) == OutcomeClass::TargetFailure)
        .or_else(|| {
            all_runs
                .iter()
                .copied()
                .filter(|r| !is_excluded_suite_fail(r))
                .find(|r| !r.record.status.is_pass())
        })
        .map(|r| r.record.run_id.clone());

    let signatures = collect_signatures(&all_runs, obs.extra_log.as_ref(), &obs.project_dir);

    let mut diagnostics: Vec<String> = Vec::new();
    let mut next_commands: Vec<String> = Vec::new();

    // 1) HarnessError: any inspected run failed at the harness/worker boundary.
    let harness_runs: Vec<&TriageRunObservation> = all_runs
        .iter()
        .copied()
        .filter(|r| classify_outcome(&r.record) == OutcomeClass::HarnessError)
        .collect();
    if !harness_runs.is_empty() {
        for r in &harness_runs {
            diagnostics.push(format!(
                "run {} ended with harness_error (exit_code={}): {}",
                r.record.run_id,
                r.record.exit_code,
                failure_summary(&r.record)
            ));
        }
        push_unique(&mut next_commands, "rewind inspect ls --status harness_error".to_string());
        let has_jvm = harness_runs
            .iter()
            .any(|r| r.record.runtime == RuntimeKind::Jvm);
        let has_py = harness_runs
            .iter()
            .any(|r| r.record.runtime == RuntimeKind::Python);
        if has_jvm {
            push_unique(
                &mut next_commands,
                "Check --agent-jar, --cp, and JVM worker launcher arguments".to_string(),
            );
        }
        if has_py {
            push_unique(
                &mut next_commands,
                "Check --python interpreter path and rewindpy worker environment".to_string(),
            );
        }
        if !has_jvm && !has_py {
            push_unique(
                &mut next_commands,
                "Check --agent-jar / --python / --cp configuration".to_string(),
            );
        }

        return TriageReport {
            category: TriageCategory::HarnessError,
            target: obs.target.clone(),
            summary: format!(
                "Harness/worker setup failed before test execution completed ({}).",
                failure_summary(&harness_runs[0].record)
            ),
            runs_executed: obs.runs_executed,
            order_dependent: false,
            zero_steps,
            unmanaged_threads_observed,
            unmanaged_thread_names,
            isolated_status,
            isolated_run_id,
            failing_run_id,
            signatures,
            recommended_verify_seeds: 0,
            diagnostics,
            next_commands,
        };
    }

    // 1b) HarnessError: the target class never loaded (not on the resolved classpath). Only when no
    // inspected run reached the target, so a class that loads in some probe is not misreported.
    let any_valid = all_runs
        .iter()
        .any(|r| classify_outcome(&r.record).is_valid_run());
    if let Some((cnf_run, cnf)) = (!any_valid)
        .then(|| {
            all_runs
                .iter()
                .find_map(|r| class_not_found_target(&r.record).map(|c| (*r, c)))
        })
        .flatten()
    {
        diagnostics.push(format!(
            "run {} never reached the target: first blocker phase=setup exception={} class={}",
            cnf_run.record.run_id, cnf.exception_type, cnf.class_name
        ));
        diagnostics.push(cnf.hint());
        for cmd in cnf.remedies(&obs.target, &obs.project_dir) {
            push_unique(&mut next_commands, cmd);
        }
        return TriageReport {
            category: TriageCategory::HarnessError,
            target: obs.target.clone(),
            summary: format!(
                "Target class {} is not on the resolved classpath ({}): the test never ran. Compile the test classes or fix the classpath/module selection.",
                cnf.class_name, cnf.exception_type
            ),
            runs_executed: obs.runs_executed,
            order_dependent: false,
            zero_steps,
            unmanaged_threads_observed,
            unmanaged_thread_names,
            isolated_status,
            isolated_run_id,
            failing_run_id,
            signatures,
            recommended_verify_seeds: 0,
            diagnostics,
            next_commands,
        };
    }

    // 2) OrderDependency: isolated pass vs a suite failure of the victim itself, or
    // --test-order-seed disagreement (comparing `TargetPass` vs `TargetFailure` exclusively).
    // A state-leak signal alone, a suite failure of another test, or an inconclusive comparison
    // where per-test assertion entries exist without the victim is only a hint, never order
    // dependency of the victim.
    let suite_failed_raw = obs
        .isolated_run
        .as_ref()
        .is_some_and(|r| classify_outcome(&r.record) == OutcomeClass::TargetPass)
        && obs
            .suite_run
            .as_ref()
            .is_some_and(|r| classify_outcome(&r.record) == OutcomeClass::TargetFailure);
    let isolated_pass_suite_fail = if suite_failed_raw {
        match compare_suite_victim_pollution(iso_victim_state, suite_victim_state) {
            SuiteVictimComparison::Confirmed => true,
            SuiteVictimComparison::Refuted => {
                diagnostics.push(format!(
                    "suite run failed while the isolated run passed, but the failing test in the suite was not '{}' (not order pollution of the victim)",
                    obs.target
                ));
                false
            }
            SuiteVictimComparison::Inconclusive => {
                if suite_victim_state
                    .is_some_and(|s| s.has_per_test_entries && !s.victim_present)
                {
                    diagnostics.push(format!(
                        "inconclusive: suite run failed while the isolated run passed, but per-test assertion entries did not include '{}' (victim absent)",
                        obs.target
                    ));
                } else {
                    diagnostics.push(format!(
                        "inconclusive: suite run failed while the isolated run passed, but affirmative victim-level assertion evidence for '{}' was missing",
                        obs.target
                    ));
                }
                false
            }
        }
    } else {
        false
    };

    let order_seed_disagreed = if !obs.order_runs.is_empty() {
        let mut any_pass = false;
        let mut any_fail = false;
        for r in obs.isolated_run.iter().chain(obs.order_runs.iter()) {
            match classify_outcome(&r.record) {
                OutcomeClass::TargetPass => any_pass = true,
                OutcomeClass::TargetFailure => any_fail = true,
                _ => {}
            }
        }
        any_pass && any_fail
    } else {
        false
    };

    let state_leak_matched = signatures
        .iter()
        .any(|m| m.id == "order_dependent_state_leak")
        || all_runs.iter().any(|r| has_state_leak_failure(&r.record));

    let brittle_raw = obs
        .isolated_run
        .as_ref()
        .is_some_and(|r| classify_outcome(&r.record) == OutcomeClass::TargetFailure)
        && obs
            .suite_run
            .as_ref()
            .is_some_and(|r| classify_outcome(&r.record) == OutcomeClass::TargetPass);
    let brittle = if brittle_raw {
        match compare_suite_victim_brittle(iso_victim_state, suite_victim_state) {
            SuiteVictimComparison::Confirmed => {
                diagnostics.push(
                    "Brittle test fails alone but passes after a suite state setter".to_string(),
                );
                true
            }
            SuiteVictimComparison::Refuted => {
                diagnostics.push(format!(
                    "suite run passed while the isolated run failed, but per-test assertion entries recorded '{}' failing",
                    obs.target
                ));
                false
            }
            SuiteVictimComparison::Inconclusive => {
                if iso_victim_state
                    .is_some_and(|s| s.victim_present && s.victim_failed == Some(false))
                {
                    diagnostics.push(format!(
                        "inconclusive: suite run passed while the isolated run failed, but per-test assertion entries recorded '{}' passing in the isolated run (ambiguous aggregate failure ownership)",
                        obs.target
                    ));
                } else if suite_victim_state
                    .is_some_and(|s| s.has_per_test_entries && !s.victim_present)
                    || iso_victim_state
                        .is_some_and(|s| s.has_per_test_entries && !s.victim_present)
                {
                    diagnostics.push(format!(
                        "inconclusive: suite run passed while the isolated run failed, but per-test assertion entries did not include '{}' (victim absent)",
                        obs.target
                    ));
                } else {
                    diagnostics.push(format!(
                        "inconclusive: suite run passed while the isolated run failed, but affirmative victim-level assertion evidence for '{}' was missing",
                        obs.target
                    ));
                }
                false
            }
        }
    } else {
        false
    };
    let order_bisect_cmd = if !obs.suite_tests.is_empty() {
        format!("rewind bisect order -- {}", obs.suite_tests.join(" "))
    } else if let Some(suite) = &obs.suite_target {
        if suite != &obs.target {
            format!("rewind bisect order -- {suite} {}", obs.target)
        } else {
            format!("rewind bisect order -- {suite}")
        }
    } else {
        format!("rewind bisect order -- {}", obs.target)
    };
    let order_confirmed = brittle || isolated_pass_suite_fail || order_seed_disagreed;
    if !order_confirmed && (state_leak_matched || suite_failed_raw || brittle_raw) {
        if state_leak_matched {
            diagnostics.push(
                "failure metadata or logs matched state_leak / static_mutation / order_dependent_state_leak (hint only: order dependence of the target was not observed)"
                    .to_string(),
            );
        }
        push_unique(&mut next_commands, order_bisect_cmd.clone());
    }
    if order_confirmed {
        if isolated_pass_suite_fail {
            diagnostics.push(
                "isolated run passed while suite run failed, indicating cross-test order pollution"
                    .to_string(),
            );
        }
        if order_seed_disagreed {
            diagnostics.push(
                "--test-order-seed runs disagreed (pass vs fail), indicating intra-module order dependency"
                    .to_string(),
            );
        }
        if state_leak_matched {
            diagnostics.push(
                "failure metadata or logs matched state_leak / static_mutation / order_dependent_state_leak"
                    .to_string(),
            );
        }

        push_unique(&mut next_commands, order_bisect_cmd);
        if let Some(fid) = &failing_run_id {
            push_unique(&mut next_commands, format!("rewind inspect where {fid}"));
        }

        return TriageReport {
            category: TriageCategory::OrderDependency,
            target: obs.target.clone(),
            summary: format!(
                "Failure is order-dependent for '{}' (cross-test pollution or test-order sensitivity).",
                obs.target
            ),
            runs_executed: obs.runs_executed,
            order_dependent: true,
            zero_steps,
            unmanaged_threads_observed,
            unmanaged_thread_names,
            isolated_status,
            isolated_run_id,
            failing_run_id,
            signatures,
            recommended_verify_seeds: 0,
            diagnostics,
            next_commands,
        };
    }

    // 3) EnvironmentFailure (bind_collision / explicit environment_failure without port_leak)
    //    vs Infrastructure (infra log signatures, wall_timeout / exit 137, or external/network IO failure).
    let has_port_leak = all_runs.iter().any(|r| {
        r.record
            .failure
            .as_ref()
            .is_some_and(|f| f.kind.eq_ignore_ascii_case("port_leak"))
    });
    let bind_collision_sigs: Vec<&LogSignatureMatch> = signatures
        .iter()
        .filter(|m| m.id == "bind_collision")
        .collect();
    let explicit_env_failure_run = all_runs.iter().copied().find(|r| {
        !r.record.status.is_pass()
            && r.record.failure.as_ref().is_some_and(|f| {
                let k = f.kind.to_ascii_lowercase();
                k == "environment_failure" || k == "bind_collision"
            })
    });

    if !has_port_leak && (!bind_collision_sigs.is_empty() || explicit_env_failure_run.is_some()) {
        for sig in &bind_collision_sigs {
            diagnostics.push(format!(
                "matched environment signature '{}' from {}: {}",
                sig.label, sig.source, sig.matched_text
            ));
            for cmd in &sig.next_commands {
                if !cmd.contains("--seeds")
                    && !cmd.contains("--all-deterministic")
                    && !cmd.contains("--sleep-sweep")
                    && !cmd.contains("rewind prove")
                {
                    push_unique(&mut next_commands, cmd.clone());
                }
            }
        }
        if let Some(env_run) = explicit_env_failure_run {
            diagnostics.push(format!(
                "run {} failed with environment/bind failure ({})",
                env_run.record.run_id,
                failure_summary(&env_run.record)
            ));
        }
        push_unique(
            &mut next_commands,
            format!("rewind inspect why-no-repro --target {}", obs.target),
        );

        let summary = if let Some(first) = bind_collision_sigs.first() {
            format!(
                "Environment failure detected ({}): {}",
                first.label, first.matched_text
            )
        } else {
            format!(
                "Environment failure detected for '{}' (not a concurrency schedule bug).",
                obs.target
            )
        };

        return TriageReport {
            category: TriageCategory::EnvironmentFailure,
            target: obs.target.clone(),
            summary,
            runs_executed: obs.runs_executed,
            order_dependent: false,
            zero_steps,
            unmanaged_threads_observed,
            unmanaged_thread_names,
            isolated_status,
            isolated_run_id,
            failing_run_id,
            signatures,
            recommended_verify_seeds: 0,
            diagnostics,
            next_commands,
        };
    }

    let infra_sigs: Vec<&LogSignatureMatch> = signatures
        .iter()
        .filter(|m| m.category == SignatureCategory::Infra && (!has_port_leak || m.id != "bind_collision"))
        .collect();
    let has_wall_timeout_or_137 = all_runs.iter().any(|r| {
        !r.record.status.is_pass()
            && (r.record.exit_code == 137
                || (r.record.status == RunStatus::Timeout
                    && r.record
                        .failure
                        .as_ref()
                        .is_some_and(|f| f.kind == "wall_timeout")))
    });
    let has_external_io_failure = all_runs.iter().any(|r| {
        !r.record.status.is_pass()
            && r.events.iter().any(|ev| ev.kind == EventKind::ExternalIo)
            && is_external_or_network_io_failure(&r.record, &r.stdout, &r.stderr)
    });

    if !infra_sigs.is_empty() || has_wall_timeout_or_137 || has_external_io_failure {
        for sig in &infra_sigs {
            diagnostics.push(format!(
                "matched infra signature '{}' from {}: {}",
                sig.label, sig.source, sig.matched_text
            ));
            for cmd in &sig.next_commands {
                push_unique(&mut next_commands, cmd.clone());
            }
        }
        if has_wall_timeout_or_137 {
            diagnostics.push(
                "run hit wall-clock timeout (wall_timeout) or OS SIGKILL (exit_code=137)"
                    .to_string(),
            );
        }
        if has_external_io_failure {
            diagnostics.push(
                "non-passing run recorded EventKind::ExternalIo with external/network I/O failure"
                    .to_string(),
            );
        }

        push_unique(
            &mut next_commands,
            format!("rewind inspect why-no-repro --target {}", obs.target),
        );
        push_unique(
            &mut next_commands,
            format!(
                "rewind check --detect-external-io --fail-on-external-io --seeds 1 -- {}",
                obs.target
            ),
        );

        let summary = if let Some(first) = infra_sigs.first() {
            format!(
                "Infrastructure/environment failure detected ({}): {}",
                first.label, first.matched_text
            )
        } else if has_wall_timeout_or_137 {
            "Infrastructure failure detected (wall-clock timeout or SIGKILL exit 137).".to_string()
        } else {
            "Infrastructure failure detected (unvirtualized external/network I/O failure)."
                .to_string()
        };

        return TriageReport {
            category: TriageCategory::Infrastructure,
            target: obs.target.clone(),
            summary,
            runs_executed: obs.runs_executed,
            order_dependent: false,
            zero_steps,
            unmanaged_threads_observed,
            unmanaged_thread_names,
            isolated_status,
            isolated_run_id,
            failing_run_id,
            signatures,
            recommended_verify_seeds: 0,
            diagnostics,
            next_commands,
        };
    }

    // 3b) TargetNotReached (when no run reached the target validly, e.g. `0 tests collected` or
    //     `target_reached == Some(false)`): never fall through to product-failure classification.
    if !any_valid {
        if let Some(nr_run) = all_runs
            .iter()
            .copied()
            .find(|r| classify_outcome(&r.record) == OutcomeClass::TargetNotReached)
        {
            diagnostics.push(format!(
                "run {} did not reach target '{}' (target_not_reached): {}",
                nr_run.record.run_id,
                obs.target,
                failure_summary(&nr_run.record)
            ));
            let nr_records: Vec<RunRecord> = all_runs
                .iter()
                .filter(|r| classify_outcome(&r.record) == OutcomeClass::TargetNotReached)
                .map(|r| r.record.clone())
                .collect();
            if let Some(guidance) = crate::schema::no_tests_executed_guidance(&nr_records) {
                diagnostics.push(guidance);
            }
            push_unique(
                &mut next_commands,
                format!("rewind inspect where {}", nr_run.record.run_id),
            );
            push_unique(
                &mut next_commands,
                format!("rewind inspect why-no-repro --target {}", obs.target),
            );
            return TriageReport {
                category: TriageCategory::HarnessError,
                target: obs.target.clone(),
                summary: format!(
                    "Target '{}' was not reached / executed no tests ({}); no product test execution occurred.",
                    obs.target,
                    failure_summary(&nr_run.record)
                ),
                runs_executed: obs.runs_executed,
                order_dependent: false,
                zero_steps,
                unmanaged_threads_observed,
                unmanaged_thread_names,
                isolated_status,
                isolated_run_id,
                failing_run_id,
                signatures,
                recommended_verify_seeds: 0,
                diagnostics,
                next_commands,
            };
        }
    }

    // 4) OutsideManagedBoundary: InstrumentationAbort (UnmanagedError, Divergence, Error, linkage
    //    corruption), unmanaged_threads_observed > 0, !is_replayable(), or steps == 0.
    let outside_boundary = !all_runs.is_empty()
        && all_runs.iter().any(|r| {
            classify_outcome(&r.record) == OutcomeClass::InstrumentationAbort
                || r.record.status == RunStatus::UnmanagedError
                || r.record.unmanaged_threads_observed.unwrap_or(0) > 0
                || !r.record.is_replayable()
                || r.record.steps == 0
                || r.events.iter().any(|ev| ev.kind == EventKind::Unmanaged)
        });

    if outside_boundary {
        if let Some(abort_run) = all_runs
            .iter()
            .copied()
            .find(|r| classify_outcome(&r.record) == OutcomeClass::InstrumentationAbort)
        {
            diagnostics.push(format!(
                "run {} aborted at instrumentation boundary (instrumentation_abort): {}",
                abort_run.record.run_id,
                failure_summary(&abort_run.record)
            ));
        }
        if zero_steps {
            diagnostics.push(
                "zero_steps=true (steps == 0): execution did not enter Rewind-managed steps"
                    .to_string(),
            );
        }
        if unmanaged_threads_observed > 0 {
            let names_desc = if unmanaged_thread_names.is_empty() {
                "unnamed".to_string()
            } else {
                unmanaged_thread_names.join(", ")
            };
            diagnostics.push(format!(
                "unmanaged_threads_observed={unmanaged_threads_observed} ({names_desc})"
            ));
        }
        if all_runs
            .iter()
            .any(|r| r.record.status == RunStatus::UnmanagedError || !r.record.is_replayable())
        {
            diagnostics.push(
                "run is non-replayable or reported unmanaged_error outside deterministic scheduler"
                    .to_string(),
            );
        }

        push_unique(
            &mut next_commands,
            format!("rewind inspect why-no-repro --target {}", obs.target),
        );
        // `--preempt-on` is a Python-only (rewindpy) flag; never suggest it for a JVM target.
        let python = all_runs
            .iter()
            .any(|r| r.record.runtime == RuntimeKind::Python);
        let preempt = if python { " --preempt-on line" } else { "" };
        push_unique(
            &mut next_commands,
            format!("rewind check --fail-on-unmanaged{preempt} -- {}", obs.target),
        );
        push_unique(
            &mut next_commands,
            if python {
                "Verify --preempt-on line covers all worker threads".to_string()
            } else {
                "Verify -javaagent instrumentation covers all worker threads".to_string()
            },
        );

        return TriageReport {
            category: TriageCategory::OutsideManagedBoundary,
            target: obs.target.clone(),
            summary: format!(
                "Execution escaped or bypassed Rewind's managed boundary (zero_steps={zero_steps}, unmanaged_threads_observed={unmanaged_threads_observed})."
            ),
            runs_executed: obs.runs_executed,
            order_dependent: false,
            zero_steps,
            unmanaged_threads_observed,
            unmanaged_thread_names,
            isolated_status,
            isolated_run_id,
            failing_run_id,
            signatures,
            recommended_verify_seeds: 0,
            diagnostics,
            next_commands,
        };
    }

    // 5) StatisticalHypothesis vs ConcurrencyOrTiming vs DeterministicFailure.
    let has_statistical_sig = signatures
        .iter()
        .any(|m| m.id == "statistical_assertion");
    let has_entropy_reads = all_runs.iter().any(|r| {
        r.entropy_reads > 0 || r.events.iter().any(|ev| ev.kind == EventKind::Random)
    });

    let schedule_flipped = if !obs.schedule_runs.is_empty() {
        let mut any_pass = false;
        let mut any_fail = false;
        let iso_iter = obs
            .isolated_run
            .iter()
            .filter(|r| !r.record.perturbations.seed_entropy);
        for r in iso_iter.chain(obs.schedule_runs.iter()) {
            match classify_outcome(&r.record) {
                OutcomeClass::TargetPass => any_pass = true,
                OutcomeClass::TargetFailure => any_fail = true,
                _ => {}
            }
        }
        any_pass && any_fail
    } else {
        false
    };

    let entropy_flipped = if !obs.entropy_runs.is_empty() {
        let mut any_pass = false;
        let mut any_fail = false;
        let iso_iter = obs
            .isolated_run
            .iter()
            .filter(|r| !r.record.perturbations.seed_entropy);
        for r in iso_iter.chain(obs.entropy_runs.iter()) {
            match classify_outcome(&r.record) {
                OutcomeClass::TargetPass => any_pass = true,
                OutcomeClass::TargetFailure => any_fail = true,
                _ => {}
            }
        }
        any_pass && any_fail
    } else {
        false
    };

    let has_multi_thread_overlap = all_runs
        .iter()
        .any(|r| infer_concurrent_step_window(&r.events).0.is_some());
    let is_single_or_offline = obs.suite_run.is_none()
        && obs.order_runs.is_empty()
        && obs.schedule_runs.is_empty()
        && obs.entropy_runs.is_empty();

    if (has_statistical_sig && has_entropy_reads && entropy_flipped && !schedule_flipped)
        || (has_statistical_sig
            && is_single_or_offline
            && !schedule_flipped
            && !has_multi_thread_overlap)
    {
        diagnostics.push(
            "matched statistical/stochastic assertion failure (statistical_assertion)".to_string(),
        );
        if entropy_flipped {
            diagnostics.push(
                "outcome flipped across --seed-entropy probes while remaining invariant across schedule seeds"
                    .to_string(),
            );
        }
        diagnostics.push(
            "expected per-run false-failure rate alpha ~1%-5% compounds across N repeated runs as 1 - (1 - alpha)^N (e.g. ~39% at 10 runs, ~64% at 20 runs for alpha=5%); pin RNG seed, widen sample size, or adjust statistical tolerance"
                .to_string(),
        );

        push_unique(
            &mut next_commands,
            format!("rewind check --seed-entropy -- {}", obs.target),
        );
        if let Some(fid) = &failing_run_id {
            push_unique(&mut next_commands, format!("rewind inspect where {fid}"));
        }
        push_unique(
            &mut next_commands,
            format!("rewind build diagnose --dir {}", obs.project_dir.display()),
        );

        return TriageReport {
            category: TriageCategory::StatisticalHypothesis,
            target: obs.target.clone(),
            summary: format!(
                "Failure in '{}' is a statistical/stochastic hypothesis check (not a schedule race): per-run false-failure rate alpha ~1-5% compounds over repeated runs as 1 - (1 - alpha)^N; pin RNG seed or widen sample size/tolerance.",
                obs.target
            ),
            runs_executed: obs.runs_executed,
            order_dependent: false,
            zero_steps,
            unmanaged_threads_observed,
            unmanaged_thread_names,
            isolated_status,
            isolated_run_id,
            failing_run_id,
            signatures,
            recommended_verify_seeds: 0,
            diagnostics,
            next_commands,
        };
    }

    // Dispatch strictly by OutcomeClass: deterministic/concurrency verdicts are restricted to
    // validated `TargetFailure` outcomes belonging to the target; refuted or unattributed
    // suite failures are never blamed on the passing victim.
    let target_fail_obs = all_runs
        .iter()
        .copied()
        .filter(|r| !is_excluded_suite_fail(r))
        .find(|r| classify_outcome(&r.record) == OutcomeClass::TargetFailure);
    if let Some(fail_obs) = target_fail_obs {
        let (conc_first, _) = infer_concurrent_step_window(&fail_obs.events);
        let has_overlap = conc_first.is_some();
        let is_conc_status = matches!(fail_obs.record.status, RunStatus::Deadlock | RunStatus::Timeout);
        let is_conc_kind = fail_obs
            .record
            .failure
            .as_ref()
            .is_some_and(|f| is_concurrency_failure_kind(&f.kind))
            // Suspected timing margin under step-cost dilation is a tag, not a failure kind.
            || fail_obs.record.perturbation_kind.as_deref() == Some("step_cost");

        if has_overlap || is_conc_status || is_conc_kind || schedule_flipped {
            let rec_seeds = compute_prior_recommended_seeds(&obs.target, &obs.prior_runs);
            if let Some(step) = conc_first {
                diagnostics.push(format!(
                    "concurrent thread overlap detected starting at step {step} in run {}",
                    fail_obs.record.run_id
                ));
            }
            if is_conc_status || is_conc_kind {
                diagnostics.push(format!(
                    "run {} failed with concurrency/timing signal ({})",
                    fail_obs.record.run_id,
                    failure_summary(&fail_obs.record)
                ));
            }

            push_unique(
                &mut next_commands,
                format!("rewind inspect where {}", fail_obs.record.run_id),
            );
            push_unique(
                &mut next_commands,
                format!(
                    "rewind check --all-deterministic --seeds 50 -- {}",
                    obs.target
                ),
            );
            push_unique(
                &mut next_commands,
                format!("rewind check --sleep-sweep -- {}", obs.target),
            );
            push_unique(
                &mut next_commands,
                format!("rewind prove {}", fail_obs.record.run_id),
            );

            return TriageReport {
                category: TriageCategory::ConcurrencyOrTiming,
                target: obs.target.clone(),
                summary: format!(
                    "Failure in '{}' exhibits concurrency or virtual-timing sensitivity ({}).",
                    obs.target,
                    failure_summary(&fail_obs.record)
                ),
                runs_executed: obs.runs_executed,
                order_dependent: false,
                zero_steps,
                unmanaged_threads_observed,
                unmanaged_thread_names,
                isolated_status,
                isolated_run_id,
                failing_run_id,
                signatures,
                recommended_verify_seeds: rec_seeds,
                diagnostics,
                next_commands,
            };
        }

        // DeterministicFailure: single-threaded / deterministic assertion or ABI linkage failure.
        diagnostics.push(format!(
            "deterministic failure in run {} with {} managed step(s) and no concurrent thread overlap: {}",
            fail_obs.record.run_id,
            fail_obs.record.steps,
            failure_summary(&fail_obs.record)
        ));

        push_unique(
            &mut next_commands,
            format!("rewind inspect where {}", fail_obs.record.run_id),
        );
        let mut saw_classpath_audit = false;
        for sig in &signatures {
            if sig.id == "classpath_abi_linkage" {
                for cmd in &sig.next_commands {
                    if cmd.starts_with("rewind build classpath") {
                        push_unique(&mut next_commands, cmd.clone());
                        saw_classpath_audit = true;
                    }
                }
            }
        }
        if !saw_classpath_audit
            && signatures
                .iter()
                .any(|m| m.id == "classpath_abi_linkage")
        {
            push_unique(
                &mut next_commands,
                format!("rewind build classpath --dir {}", obs.project_dir.display()),
            );
        }

        return TriageReport {
            category: TriageCategory::DeterministicFailure,
            target: obs.target.clone(),
            summary: format!(
                "Deterministic failure in '{}' ({}).",
                obs.target,
                failure_summary(&fail_obs.record)
            ),
            runs_executed: obs.runs_executed,
            order_dependent: false,
            zero_steps,
            unmanaged_threads_observed,
            unmanaged_thread_names,
            isolated_status,
            isolated_run_id,
            failing_run_id,
            signatures,
            recommended_verify_seeds: 0,
            diagnostics,
            next_commands,
        };
    }

    if let Some(budget_obs) = all_runs
        .iter()
        .copied()
        .find(|r| classify_outcome(&r.record) == OutcomeClass::StepBudgetExhausted)
    {
        let budget = budget_obs.record.max_steps;
        let higher_steps = budget
            .saturating_mul(2)
            .max(budget.saturating_add(1000))
            .max(1000);
        diagnostics.push(format!(
            "run {} exhausted the step budget (--max-steps {}): censored search-limit stop, not a prove-eligible product failure",
            budget_obs.record.run_id, budget
        ));

        push_unique(
            &mut next_commands,
            format!("rewind inspect where {}", budget_obs.record.run_id),
        );
        if budget_obs.record.granularity != "sync" {
            push_unique(
                &mut next_commands,
                format!("rewind check --granularity sync -- {}", obs.target),
            );
        }
        push_unique(
            &mut next_commands,
            format!("rewind check --max-steps {higher_steps} -- {}", obs.target),
        );

        return TriageReport {
            category: TriageCategory::StepBudgetExhausted,
            target: obs.target.clone(),
            summary: format!(
                "Run for '{}' exhausted the step budget (--max-steps {budget}) before completing; re-run with `--granularity sync` or a higher `--max-steps` instead of `rewind prove`.",
                obs.target
            ),
            runs_executed: obs.runs_executed,
            order_dependent: false,
            zero_steps,
            unmanaged_threads_observed,
            unmanaged_thread_names,
            isolated_status,
            isolated_run_id,
            failing_run_id,
            signatures,
            recommended_verify_seeds: 0,
            diagnostics,
            next_commands,
        };
    }

    // Any remaining non-TargetPass run (e.g., TargetNotReached in an order probe when isolated passed)
    // must dispatch explicitly by OutcomeClass instead of claiming "Baseline passed cleanly".
    if let Some(non_pass_obs) = all_runs
        .iter()
        .copied()
        .filter(|r| !is_excluded_suite_fail(r))
        .find(|r| classify_outcome(&r.record) != OutcomeClass::TargetPass)
    {
        let cls = classify_outcome(&non_pass_obs.record);
        diagnostics.push(format!(
            "run {} ended with {} ({})",
            non_pass_obs.record.run_id,
            cls.as_str(),
            failure_summary(&non_pass_obs.record)
        ));
        push_unique(
            &mut next_commands,
            format!("rewind inspect where {}", non_pass_obs.record.run_id),
        );
        push_unique(
            &mut next_commands,
            format!("rewind inspect why-no-repro --target {}", obs.target),
        );
        let (category, summary) = match cls {
            OutcomeClass::HarnessError | OutcomeClass::TargetNotReached => (
                TriageCategory::HarnessError,
                format!(
                    "Probe run {} for '{}' did not reach the target ({}): {}",
                    non_pass_obs.record.run_id,
                    obs.target,
                    cls.as_str(),
                    failure_summary(&non_pass_obs.record)
                ),
            ),
            OutcomeClass::InstrumentationAbort => (
                TriageCategory::OutsideManagedBoundary,
                format!(
                    "Probe run {} for '{}' aborted at instrumentation boundary ({}).",
                    non_pass_obs.record.run_id,
                    obs.target,
                    failure_summary(&non_pass_obs.record)
                ),
            ),
            OutcomeClass::EnvironmentFailure => (
                TriageCategory::EnvironmentFailure,
                format!(
                    "Environment failure detected in probe run {} for '{}' ({}).",
                    non_pass_obs.record.run_id,
                    obs.target,
                    failure_summary(&non_pass_obs.record)
                ),
            ),
            OutcomeClass::StepBudgetExhausted
            | OutcomeClass::TargetPass
            | OutcomeClass::TargetFailure => unreachable!(),
        };
        return TriageReport {
            category,
            target: obs.target.clone(),
            summary,
            runs_executed: obs.runs_executed,
            order_dependent: false,
            zero_steps,
            unmanaged_threads_observed,
            unmanaged_thread_names,
            isolated_status,
            isolated_run_id,
            failing_run_id,
            signatures,
            recommended_verify_seeds: 0,
            diagnostics,
            next_commands,
        };
    }

    // Baseline passed cleanly with steps > 0 -> likely rare schedule / timing flakiness.
    let rec_seeds = compute_prior_recommended_seeds(&obs.target, &obs.prior_runs);
    let baseline_steps = obs.isolated_run.as_ref().map_or(0, |r| r.record.steps);
    diagnostics.push(format!(
        "baseline passed cleanly with {baseline_steps} managed step(s); escalate to multi-seed schedule and sleep perturbations"
    ));

    push_unique(
        &mut next_commands,
        format!(
            "rewind check --all-deterministic --seeds {rec_seeds} -- {}",
            obs.target
        ),
    );
    push_unique(
        &mut next_commands,
        format!("rewind check --sleep-sweep -- {}", obs.target),
    );

    TriageReport {
        category: TriageCategory::ConcurrencyOrTiming,
        target: obs.target.clone(),
        summary: format!(
            "Baseline run for '{}' passed cleanly ({baseline_steps} steps); test is likely sensitive to schedule interleaving or virtual timing.",
            obs.target
        ),
        runs_executed: obs.runs_executed,
        order_dependent: false,
        zero_steps,
        unmanaged_threads_observed,
        unmanaged_thread_names,
        isolated_status,
        isolated_run_id,
        failing_run_id,
        signatures,
        recommended_verify_seeds: rec_seeds,
        diagnostics,
        next_commands,
    }
}

fn read_run_observation_from_dir(
    store: &RunStore,
    record: RunRecord,
    run_dir: &Path,
) -> (TriageRunObservation, bool) {
    let (events, events_readable) = match store.read_run_events(run_dir) {
        Ok((evs, _)) => (evs, true),
        Err(_) => (Vec::new(), false),
    };
    let stdout = fs::read_to_string(run_dir.join("stdout.log")).unwrap_or_default();
    let stderr = fs::read_to_string(run_dir.join("stderr.log")).unwrap_or_default();
    let manifest_entropy = crate::manifest::InputManifest::read_from_file(&run_dir.join("manifest.json"))
        .map(|m| m.entropy_reads)
        .unwrap_or(0);
    let random_event_count = events
        .iter()
        .filter(|ev| ev.kind == EventKind::Random)
        .count() as u64;
    let entropy_reads = manifest_entropy.max(random_event_count);
    (
        TriageRunObservation {
            record,
            events,
            stdout,
            stderr,
            entropy_reads,
        },
        events_readable,
    )
}

fn execute_probe_run(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
) -> Result<(TriageRunObservation, bool, bool)> {
    let mut probe_req = req.clone();
    probe_req.mode = RunMode::Check;
    probe_req.pass_fast = false;
    probe_req.no_cache = true;

    let outcome = execute_single_run_detailed(store, adapter, &probe_req)?;
    let run_dir = store.root().join(&outcome.record.run_id);
    let (obs, events_readable) = read_run_observation_from_dir(store, outcome.record, &run_dir);

    let mut deleted = false;
    if classify_outcome(&obs.record) == OutcomeClass::TargetPass && !outcome.cache_hit {
        if store.delete_run(&obs.record.run_id).is_ok() {
            deleted = true;
        }
    }
    Ok((obs, deleted, events_readable))
}

fn read_extra_log(path: Option<&Path>) -> Result<Option<(String, String)>> {
    let Some(p) = path else {
        return Ok(None);
    };
    let text = fs::read_to_string(p)
        .with_context(|| format!("failed to read extra triage log {}", p.display()))?;
    Ok(Some((p.display().to_string(), text)))
}

fn load_prior_runs(store: &RunStore, target: &str) -> Vec<RunRecord> {
    store
        .list_runs(None, Some(target), 0)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.target == target)
        .collect()
}

fn is_specific_test_target(target: &str) -> bool {
    target.contains("::") || target.contains('#')
}

/// Run lightweight, bounded triage probes (or inspect `existing_run_id` without re-running)
/// and classify the failure/flakiness root cause.
pub fn run_triage(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &TriageRequest,
) -> Result<TriageReport> {
    let extra_log = read_extra_log(req.extra_log_path.as_deref())?;

    if let Some(existing_id) = req.existing_run_id.as_deref() {
        let (record, run_dir) = store.read_run_record(existing_id)?;
        let target = record.target.clone();
        let prior_runs: Vec<RunRecord> = load_prior_runs(store, &target)
            .into_iter()
            .filter(|r| r.run_id != record.run_id)
            .collect();
        let (obs, _) = read_run_observation_from_dir(store, record, &run_dir);

        let observations = TriageObservations {
            target,
            suite_target: req.suite_target.clone(),
            suite_tests: req.suite_tests.clone(),
            project_dir: req.project_dir.clone(),
            runs_executed: 0,
            isolated_run: Some(obs),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log,
            prior_runs,
        };
        return Ok(classify_triage_observations(&observations));
    }

    let target = req.base_req.target.clone();
    let prior_runs = load_prior_runs(store, &target);

    let mut runs_executed = 0usize;
    let (iso_obs, iso_deleted, iso_events_readable) =
        execute_probe_run(store, adapter, &req.base_req)?;
    runs_executed += 1;

    let mut suite_obs: Option<TriageRunObservation> = None;
    let mut suite_events_readable = true;
    let mut order_runs: Vec<TriageRunObservation> = Vec::new();
    let mut schedule_runs: Vec<TriageRunObservation> = Vec::new();
    let mut entropy_runs: Vec<TriageRunObservation> = Vec::new();

    let iso_outcome = classify_outcome(&iso_obs.record);
    let baseline_clean_pass = iso_outcome == OutcomeClass::TargetPass
        && iso_obs.record.steps > 0
        && iso_obs.record.is_replayable()
        && iso_obs.record.unmanaged_threads_observed.unwrap_or(0) == 0;

    let is_suite_target = req.suite_tests.len() > 1 || !is_specific_test_target(&target);

    if baseline_clean_pass || iso_outcome == OutcomeClass::TargetFailure {
        if let Some(suite) = &req.suite_target {
            if iso_events_readable {
                let mut suite_req = req.base_req.clone();
                suite_req.target = suite.clone();
                let (obs, _deleted, s_readable) = execute_probe_run(store, adapter, &suite_req)?;
                runs_executed += 1;
                suite_events_readable = s_readable;
                suite_obs = Some(obs);
            }
        } else if is_suite_target && req.order_seeds > 0 {
            for order_seed in 1..=req.order_seeds {
                let mut order_req = req.base_req.clone();
                order_req.perturbations.test_order_seed = Some(order_seed);
                let (obs, _deleted, _) = execute_probe_run(store, adapter, &order_req)?;
                runs_executed += 1;
                let order_outcome = classify_outcome(&obs.record);
                let disagreed = if baseline_clean_pass {
                    order_outcome == OutcomeClass::TargetFailure
                } else {
                    order_outcome == OutcomeClass::TargetPass
                };
                order_runs.push(obs);
                if disagreed {
                    break;
                }
            }
        }
    }

    let iso_sigs = collect_signatures(&[&iso_obs], extra_log.as_ref(), &req.project_dir);
    let iso_has_stat_sig = iso_sigs.iter().any(|m| m.id == "statistical_assertion");
    let iso_has_entropy = iso_obs.entropy_reads > 0
        || iso_obs.events.iter().any(|ev| ev.kind == EventKind::Random);
    let iso_probe_eligible = iso_outcome.is_valid_run()
        && iso_obs.record.steps > 0
        && iso_obs.record.is_replayable()
        && iso_obs.record.unmanaged_threads_observed.unwrap_or(0) == 0
        && suite_obs
            .as_ref()
            .is_none_or(|s| classify_outcome(&s.record) == OutcomeClass::TargetPass)
        && order_runs
            .iter()
            .all(|r| classify_outcome(&r.record) == OutcomeClass::TargetPass);

    if iso_probe_eligible && (iso_has_entropy || iso_has_stat_sig) {
        for probe_seed in 1..=2u64 {
            let mut sched_req = req.base_req.clone();
            sched_req.seed = probe_seed;
            sched_req.perturbations.seed_entropy = false;
            let (obs, _deleted, _) = execute_probe_run(store, adapter, &sched_req)?;
            runs_executed += 1;
            schedule_runs.push(obs);
        }
        for probe_seed in 1..=2u64 {
            let mut ent_req = req.base_req.clone();
            ent_req.seed = probe_seed;
            ent_req.perturbations.seed_entropy = true;
            let (obs, _deleted, _) = execute_probe_run(store, adapter, &ent_req)?;
            runs_executed += 1;
            entropy_runs.push(obs);
        }
    }

    let observations = TriageObservations {
        target,
        suite_target: req.suite_target.clone(),
        suite_tests: req.suite_tests.clone(),
        project_dir: req.project_dir.clone(),
        runs_executed,
        isolated_run: Some(iso_obs),
        suite_run: suite_obs,
        order_runs,
        schedule_runs,
        entropy_runs,
        extra_log,
        prior_runs,
    };

    let mut report = classify_triage_observations(&observations);
    if !iso_events_readable {
        report.diagnostics.push(
            "inconclusive: isolated run events.jsonl could not be read for victim attribution"
                .to_string(),
        );
    }
    if !suite_events_readable {
        report.diagnostics.push(
            "inconclusive: suite run events.jsonl could not be read for victim attribution"
                .to_string(),
        );
    }
    if iso_deleted {
        report.isolated_run_id = None;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::WorkerCommand;
    use crate::schema::{
        FailureInfo, PerturbationConfig, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
        DEFAULT_VIRTUAL_CPUS,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;

    fn base_test_req(target: &str) -> RunRequest {
        RunRequest {
            runtime: RuntimeKind::Python,
            target: target.to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 200,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:triage".to_string(),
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
            wall_timeout_ms: 5000,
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

    fn dummy_record(run_id: &str, target: &str, status: RunStatus, steps: u64) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: target.to_string(),
            command: vec!["python".to_string()],
            inputs_hash: "sha256:triage".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 200,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps,
            virtual_time_ns: 100,
            event_count: 2,
            event_hash: "sha256:ev".to_string(),
            failure: None,
            started_at_utc: "2026-01-01T00:00:00Z".to_string(),
            duration_ms: 5,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: None,
            target_name: None,
            target_entry: None,
            assertion_entry: None,
            causal_boundary_reached: None,
            valid_completion: None,
            first_blocker: None,
            fault_telemetry: None,
            perturbation_induced: None,
            perturbation_kind: None,
            signature_matched: None,
            matched_signature: None,
            perturbations: PerturbationConfig::default(),
        }
    }

    fn step_event(step: u64, tid: &str, kind: EventKind) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t: step * 10,
            tid: tid.to_string(),
            kind,
            op: "line".to_string(),
            loc: format!("app.py:{step}"),
            res: String::new(),
            detail: String::new(),
        }
    }

    struct ScriptedTriageAdapter {
        calls: Arc<AtomicUsize>,
        script_body: String,
    }

    impl ScriptedTriageAdapter {
        fn new(script_body: &str) -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
                script_body: script_body.to_string(),
            }
        }
    }

    impl WorkerAdapter for ScriptedTriageAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), self.script_body.clone()],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn triage_detects_order_dependency_between_isolated_pass_and_suite_fail() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = ScriptedTriageAdapter::new(
            r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
target=$(sed -n 's/.*"target": *"\([^"]*\)".*/\1/p' "$cfg")

cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"suite.py:1","res":"","detail":""}
EOF

if [ "$target" = "tests/test_suite.py::test_victim" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
  exit 0
else
  cat >> "$run_dir/events.jsonl" <<EOF
{"step":2,"t":20,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"suite.py:2","res":"tests/test_suite.py::test_polluter","detail":""}
{"step":3,"t":30,"tid":"T0","kind":"STEP","op":"ASSERTION_ENTRY","loc":"suite.py:3","res":"tests/test_suite.py::test_victim","detail":"AssertionError"}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion","message":"expected clean state","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi
"#,
        );

        let mut req = TriageRequest::new(
            base_test_req("tests/test_suite.py::test_victim"),
            dir.path().to_path_buf(),
        );
        req.suite_target = Some("tests/test_suite.py".to_string());
        req.suite_tests = vec![
            "tests/test_suite.py::test_polluter".to_string(),
            "tests/test_suite.py::test_victim".to_string(),
        ];

        let report = run_triage(&store, &adapter, &req).unwrap();
        assert_eq!(report.category, TriageCategory::OrderDependency);
        assert!(report.order_dependent);
        assert_eq!(report.isolated_status, Some(RunStatus::Pass));
        assert_eq!(report.runs_executed, 2);
        assert!(
            report
                .next_commands
                .first()
                .is_some_and(|c| c.starts_with("rewind bisect order")),
            "expected rewind bisect order first, got {:?}",
            report.next_commands
        );
        assert!(
            report.isolated_run_id.is_none(),
            "ephemeral passing run should be cleaned up"
        );
        let fid = report
            .failing_run_id
            .as_deref()
            .expect("failing suite run must be retained");
        assert!(store.read_run_record(fid).is_ok());
        // Only the failing suite run remains in the store.
        assert_eq!(store.list_runs(None, None, 0).unwrap().len(), 1);
    }

    #[test]
    fn triage_detects_infra_errors_from_stdout_stderr_and_logs() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let cases = [
            ("stdout", "ConnectionRefusedError: [Errno 111] Connection refused", ""),
            ("stderr", "", "connect ECONNREFUSED 127.0.0.1:5432"),
            ("stdout", "urllib.error.URLError: <urlopen error timed out>", ""),
            ("stderr", "", "Received status code 503 from server: Service Unavailable"),
            ("stderr", "", "Worker process terminated with exit 137 (SIGKILL)"),
            ("stdout", "java.lang.OutOfMemoryError: Java heap space", ""),
        ];

        for (idx, (source_kind, stdout_msg, stderr_msg)) in cases.iter().enumerate() {
            let extra_path = dir.path().join(format!("ci_{idx}.log"));
            let script = if *source_kind == "stdout" {
                format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"net.py:1","res":"","detail":""}}
EOF
echo "{stdout_msg}"
cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{{"kind":"runtime_error","message":"infra fail","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
exit 1
"#
                )
            } else {
                format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"net.py:1","res":"","detail":""}}
EOF
echo "{stderr_msg}" >&2
cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{{"kind":"runtime_error","message":"infra fail","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
exit 1
"#
                )
            };

            let adapter = ScriptedTriageAdapter::new(&script);
            let req = TriageRequest::new(
                base_test_req(&format!("tests/test_infra.py::test_{idx}")),
                dir.path().to_path_buf(),
            );
            let report = run_triage(&store, &adapter, &req).unwrap();
            assert_eq!(
                report.category,
                TriageCategory::Infrastructure,
                "failed for case {idx}"
            );
            assert!(
                report
                    .signatures
                    .iter()
                    .any(|m| m.category == SignatureCategory::Infra),
                "expected infra signature for case {idx}"
            );
            assert!(report
                .next_commands
                .iter()
                .any(|c| c.contains("rewind inspect why-no-repro")));
            assert!(report
                .next_commands
                .iter()
                .any(|c| c.contains("--fail-on-external-io")));
            assert!(
                !report
                    .next_commands
                    .iter()
                    .any(|c| c.contains("--seeds 200") || c.contains("rewind prove")),
                "infra triage must never recommend 200 schedule seeds or prove: {:?}",
                report.next_commands
            );

            // Also verify detection when the same infra text arrives solely via extra_log_path.
            let combined_log = if stdout_msg.is_empty() {
                *stderr_msg
            } else {
                *stdout_msg
            };
            fs::write(&extra_path, combined_log).unwrap();
            let rec = dummy_record(
                &format!("existing_infra_{idx}"),
                "tests/test_infra.py::test_log",
                RunStatus::Fail,
                2,
            );
            let obs = TriageObservations {
                target: rec.target.clone(),
                suite_target: None,
                suite_tests: Vec::new(),
                project_dir: dir.path().to_path_buf(),
                runs_executed: 0,
                isolated_run: Some(TriageRunObservation {
                    record: rec,
                    events: vec![step_event(1, "T0", EventKind::Step)],
                    stdout: String::new(),
                    stderr: String::new(),
                    entropy_reads: 0,
                }),
                suite_run: None,
                order_runs: Vec::new(),
                schedule_runs: Vec::new(),
                entropy_runs: Vec::new(),
                extra_log: Some((
                    extra_path.display().to_string(),
                    fs::read_to_string(&extra_path).unwrap(),
                )),
                prior_runs: Vec::new(),
            };
            let log_report = classify_triage_observations(&obs);
            assert_eq!(log_report.category, TriageCategory::Infrastructure);
        }
    }

    #[test]
    fn triage_detects_harness_error_before_test_runs() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = ScriptedTriageAdapter::new(
            r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"harness_error","exitCode":2,"steps":0,"virtualTimeNs":0,"failure":{"kind":"missing_agent_jar","message":"agent jar not found","step":null,"thread":null,"location":null,"deadlock":null,"divergence":null}}
EOF
exit 2
"#,
        );

        let mut base = base_test_req("com.example.AppTest");
        base.runtime = RuntimeKind::Jvm;
        let req = TriageRequest::new(base, dir.path().to_path_buf());
        let report = run_triage(&store, &adapter, &req).unwrap();

        assert_eq!(report.category, TriageCategory::HarnessError);
        assert_eq!(report.runs_executed, 1);
        assert!(report
            .next_commands
            .iter()
            .any(|c| c.contains("rewind inspect ls --status harness_error")));
        assert!(report
            .next_commands
            .iter()
            .any(|c| c.contains("--agent-jar") || c.contains("--cp")));
        assert!(!report
            .next_commands
            .iter()
            .any(|c| c.contains("--seeds 200") || c.contains("rewind prove")));
    }

    #[test]
    fn triage_detects_outside_managed_boundary_for_zero_steps_and_unmanaged_threads() {
        let dir = tempdir().unwrap();

        // Case A: zero steps (steps == 0)
        let zero_rec = dummy_record(
            "run_zero_steps",
            "tests/test_native.py::test_c_ext",
            RunStatus::Pass,
            0,
        );
        let obs_zero = TriageObservations {
            target: zero_rec.target.clone(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: zero_rec,
                events: Vec::new(),
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        };
        let report_zero = classify_triage_observations(&obs_zero);
        assert_eq!(
            report_zero.category,
            TriageCategory::OutsideManagedBoundary
        );
        assert!(report_zero.zero_steps);
        assert!(report_zero
            .diagnostics
            .iter()
            .any(|d| d.contains("zero_steps")));
        assert!(report_zero
            .next_commands
            .iter()
            .any(|c| c.contains("rewind inspect why-no-repro")));
        assert!(report_zero
            .next_commands
            .iter()
            .any(|c| c.contains("--fail-on-unmanaged")));

        // Case B: unmanaged_threads_observed > 0 and UnmanagedError
        let mut unm_rec = dummy_record(
            "run_unmanaged",
            "com.example.ExecutorTest#testPool",
            RunStatus::UnmanagedError,
            12,
        );
        unm_rec.replayable = Some(false);
        unm_rec.unmanaged_threads_observed = Some(2);
        unm_rec.unmanaged_thread_names = Some(vec![
            "ForkJoinPool-1-worker-1".to_string(),
            "pool-2-thread-1".to_string(),
        ]);

        let obs_unm = TriageObservations {
            target: unm_rec.target.clone(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: unm_rec,
                events: vec![step_event(1, "T0", EventKind::Unmanaged)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        };
        let report_unm = classify_triage_observations(&obs_unm);
        assert_eq!(report_unm.category, TriageCategory::OutsideManagedBoundary);
        assert!(!report_unm.zero_steps);
        assert_eq!(report_unm.unmanaged_threads_observed, 2);
        assert_eq!(
            report_unm.unmanaged_thread_names,
            vec!["ForkJoinPool-1-worker-1", "pool-2-thread-1"]
        );
        assert!(report_unm
            .diagnostics
            .iter()
            .any(|d| d.contains("unmanaged_threads_observed=2")));
        assert!(report_unm
            .next_commands
            .iter()
            .any(|c| c.contains("-javaagent") || c.contains("--preempt-on line")));
    }

    fn class_not_found_record(run_id: &str, target: &str, exception: &str, msg: &str) -> RunRecord {
        let mut rec = dummy_record(run_id, target, RunStatus::Fail, 0);
        rec.runtime = RuntimeKind::Jvm;
        rec.command = vec![
            "java".to_string(),
            "-cp".to_string(),
            "/w/.:/w/agent.jar".to_string(),
            "dev.rewind.agent.RewindRunner".to_string(),
        ];
        rec.target_reached = Some(false);
        rec.first_blocker = Some(crate::schema::BlockerInfo {
            phase: "setup".to_string(),
            class_name: Some(msg.to_string()),
            exception_type: Some(exception.to_string()),
            message: msg.to_string(),
            stack_top: None,
        });
        rec
    }

    fn single_run_obs(rec: RunRecord, project_dir: &Path) -> TriageObservations {
        TriageObservations {
            target: rec.target.clone(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: project_dir.to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: rec,
                events: Vec::new(),
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        }
    }

    #[test]
    fn class_not_found_target_helper_matches_only_the_target_class_setup_blocker() {
        let rec = class_not_found_record(
            "r1",
            "com.example.NopeTest#x",
            "java.lang.ClassNotFoundException",
            "com.example.NopeTest",
        );
        assert_eq!(classify_outcome(&rec), OutcomeClass::TargetNotReached);
        let cnf = class_not_found_target(&rec).expect("class-not-found detected");
        assert_eq!(cnf.class_name, "com.example.NopeTest");
        assert_eq!(cnf.classpath_entries, Some(2));
        assert!(cnf
            .hint()
            .starts_with("target class com.example.NopeTest is not on the resolved classpath (2 classpath entries;"));

        // NoClassDefFoundError with a slash-separated internal name also names the target.
        let ncdf = class_not_found_record(
            "r2",
            "com.example.NopeTest#x",
            "java.lang.NoClassDefFoundError",
            "com/example/NopeTest",
        );
        assert!(class_not_found_target(&ncdf).is_some());

        // A missing dependency class (not the target) is not this case.
        let dep = class_not_found_record(
            "r3",
            "com.example.NopeTest#x",
            "java.lang.NoClassDefFoundError",
            "org/apache/Dep",
        );
        assert!(class_not_found_target(&dep).is_none());

        // Python runs never match.
        let mut py = rec.clone();
        py.runtime = RuntimeKind::Python;
        assert!(class_not_found_target(&py).is_none());

        // Remedies: generic compile line, --gradle-task, --cp, then triage last.
        let dir = tempdir().unwrap();
        let generic = cnf.remedies("com.example.NopeTest#x", dir.path());
        assert!(generic[0].contains("Compile the test classes"));
        assert!(generic.iter().any(|c| c.contains("--gradle-task :<module>:test")));
        assert!(generic.iter().any(|c| c.contains("--cp <classpath> --junit")));
        assert_eq!(generic.last().unwrap(), "rewind triage -- com.example.NopeTest#x");

        fs::write(dir.path().join("gradlew"), "").unwrap();
        let gradle = cnf.remedies("T#x", dir.path());
        assert!(gradle[0].starts_with("./gradlew testClasses"));

        let mvn_dir = tempdir().unwrap();
        fs::write(mvn_dir.path().join("pom.xml"), "").unwrap();
        let mvn = cnf.remedies("T#x", mvn_dir.path());
        assert!(mvn[0].starts_with("mvn test-compile"));
        assert!(!mvn.iter().any(|c| c.contains("--gradle-task")));
    }

    #[test]
    fn triage_class_not_found_target_is_harness_error_with_compile_pointers() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("gradlew"), "").unwrap();
        let rec = class_not_found_record(
            "run_cnf",
            "com.example.NopeTest#x",
            "java.lang.ClassNotFoundException",
            "com.example.NopeTest",
        );
        let report = classify_triage_observations(&single_run_obs(rec, dir.path()));
        assert_eq!(report.category, TriageCategory::HarnessError);
        assert!(
            report
                .summary
                .contains("Target class com.example.NopeTest is not on the resolved classpath"),
            "{}",
            report.summary
        );
        assert!(report.next_commands[0].starts_with("./gradlew testClasses"));
        assert!(report.next_commands.iter().any(|c| c.contains("--gradle-task")));
        assert!(report.next_commands.iter().any(|c| c.contains("--cp <classpath> --junit")));
        assert_eq!(
            report.next_commands.last().unwrap(),
            "rewind triage -- com.example.NopeTest#x"
        );
        assert!(!report.next_commands.iter().any(|c| c.contains("why-no-repro")
            || c.contains("--fail-on-unmanaged")
            || c.contains("--preempt-on")));
    }

    #[test]
    fn triage_state_leak_signature_alone_is_a_hint_not_order_dependency() {
        let dir = tempdir().unwrap();
        let target = "com.example.LeakTest#x";
        let mut rec = dummy_record("iso_leak", target, RunStatus::Fail, 3);
        rec.failure = Some(crate::schema::FailureInfo {
            kind: "assertion".to_string(),
            message: "static mutation detected in com.example.Registry".to_string(),
            step: Some(2),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let report = classify_triage_observations(&single_run_obs(rec, dir.path()));
        assert_ne!(report.category, TriageCategory::OrderDependency);
        assert!(!report.order_dependent);
        assert!(report.diagnostics.iter().any(|d| d.contains("state_leak")));
        assert!(report.next_commands.iter().any(|c| c.starts_with("rewind bisect order")));
    }

    #[test]
    fn triage_suite_failure_of_another_test_is_not_victim_order_dependency() {
        let dir = tempdir().unwrap();
        let target = "com.example.VictimTest#v";
        let assertion = |res: &str, detail: &str| CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "ASSERTION_ENTRY".to_string(),
            loc: String::new(),
            res: res.to_string(),
            detail: detail.to_string(),
        };
        let mut obs = single_run_obs(dummy_record("iso", target, RunStatus::Pass, 3), dir.path());
        obs.suite_target = Some("com.example.OtherTest#o com.example.VictimTest#v".to_string());
        obs.runs_executed = 2;
        obs.suite_run = Some(TriageRunObservation {
            record: dummy_record("suite", "com.example.OtherTest#o com.example.VictimTest#v", RunStatus::Fail, 3),
            events: vec![
                assertion("com.example.OtherTest#o", "java.lang.AssertionError"),
                assertion(target, ""),
            ],
            stdout: String::new(),
            stderr: String::new(),
            entropy_reads: 0,
        });
        let report = classify_triage_observations(&obs);
        assert!(!report.order_dependent, "{report:?}");
        assert_ne!(report.category, TriageCategory::OrderDependency);

        // The same suite run where the victim itself failed is order dependency.
        obs.suite_run.as_mut().unwrap().events = vec![
            assertion("com.example.OtherTest#o", ""),
            assertion(target, "java.lang.AssertionError"),
        ];
        let report = classify_triage_observations(&obs);
        assert!(report.order_dependent);
        assert_eq!(report.category, TriageCategory::OrderDependency);
    }

    #[test]
    fn triage_outside_boundary_jvm_never_suggests_python_preempt_on() {
        let dir = tempdir().unwrap();
        let mut rec = dummy_record("run_jvm_zero", "com.example.ZeroTest#x", RunStatus::Pass, 0);
        rec.runtime = RuntimeKind::Jvm;
        let report = classify_triage_observations(&single_run_obs(rec, dir.path()));
        assert_eq!(report.category, TriageCategory::OutsideManagedBoundary);
        assert!(report.next_commands.iter().any(|c| c.contains("--fail-on-unmanaged")));
        assert!(!report.next_commands.iter().any(|c| c.contains("--preempt-on")));
    }

    #[test]
    fn triage_recommends_all_deterministic_and_sleep_sweep_when_isolated_passes_with_steps() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = ScriptedTriageAdapter::new(
            r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"race.py:1","res":"","detail":""}
{"step":2,"t":20,"tid":"T0","kind":"STEP","op":"line","loc":"race.py:2","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":20,"failure":null}
EOF
exit 0
"#,
        );

        let target = "tests/test_race.py::test_concurrent";
        let req = TriageRequest::new(base_test_req(target), dir.path().to_path_buf());
        let report = run_triage(&store, &adapter, &req).unwrap();

        assert_eq!(report.category, TriageCategory::ConcurrencyOrTiming);
        assert_eq!(report.runs_executed, 1);
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.isolated_status, Some(RunStatus::Pass));
        assert!(report.recommended_verify_seeds >= 200);
        assert!(report
            .next_commands
            .iter()
            .any(|c| c.contains(&format!(
                "rewind check --all-deterministic --seeds 200 -- {target}"
            ))));
        assert!(report
            .next_commands
            .iter()
            .any(|c| c.contains(&format!("rewind check --sleep-sweep -- {target}"))));
        // Ephemeral passing probe run must be cleaned up.
        assert!(store.list_runs(None, None, 0).unwrap().is_empty());
    }

    #[test]
    fn triage_existing_run_id_reads_logs_without_rerunning() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let run_id = "stored_run_abc";
        let (_id, run_dir) = store.allocate_run_dir(run_id).unwrap();
        let mut rec = dummy_record(
            run_id,
            "tests/test_http.py::test_fetch",
            RunStatus::Fail,
            4,
        );
        rec.failure = Some(FailureInfo {
            kind: "runtime_error".to_string(),
            message: "request aborted".to_string(),
            step: Some(4),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        store.write_run_record(&run_dir, &rec).unwrap();
        fs::write(
            run_dir.join("events.jsonl"),
            r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"http.py:1","res":"","detail":""}
"#,
        )
        .unwrap();
        fs::write(run_dir.join("stdout.log"), "starting fetch\n").unwrap();
        fs::write(
            run_dir.join("stderr.log"),
            "urllib.error.URLError: <urlopen error [Errno 61] Connection refused>\n",
        )
        .unwrap();

        let adapter = ScriptedTriageAdapter::new("exit 99");
        let mut req = TriageRequest::new(
            base_test_req("ignored_target"),
            dir.path().to_path_buf(),
        );
        req.existing_run_id = Some(run_id.to_string());

        let report = run_triage(&store, &adapter, &req).unwrap();
        assert_eq!(
            adapter.calls.load(Ordering::SeqCst),
            0,
            "existing_run_id triage must not execute the worker adapter"
        );
        assert_eq!(report.runs_executed, 0);
        assert_eq!(report.target, "tests/test_http.py::test_fetch");
        assert_eq!(report.category, TriageCategory::Infrastructure);
        assert_eq!(report.isolated_run_id.as_deref(), Some(run_id));
        assert_eq!(report.failing_run_id.as_deref(), Some(run_id));
        assert!(
            store.read_run_record(run_id).is_ok(),
            "existing run must never be deleted"
        );
    }

    #[test]
    fn triage_detects_intra_module_order_dependency_via_test_order_seed() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = ScriptedTriageAdapter::new(
            r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
order_seed=$(sed -n 's/.*"testOrderSeed": *\([0-9]*\).*/\1/p' "$cfg")

cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"suite.py:1","res":"","detail":""}
EOF

if [ -n "$order_seed" ] && [ "$order_seed" -eq 1 ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion","message":"order sensitive","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
  exit 0
fi
"#,
        );

        let req = TriageRequest::new(
            base_test_req("tests/test_suite.py"),
            dir.path().to_path_buf(),
        );
        let report = run_triage(&store, &adapter, &req).unwrap();
        assert_eq!(report.category, TriageCategory::OrderDependency);
        assert!(report.order_dependent);
        // Baseline (seed 0) + testOrderSeed=1 (stopped early on failure).
        assert_eq!(report.runs_executed, 2);
        assert!(report.failing_run_id.is_some());
        assert_eq!(store.list_runs(None, None, 0).unwrap().len(), 1);
    }

    #[test]
    fn triage_classifies_concurrent_vs_deterministic_failure() {
        let dir = tempdir().unwrap();

        // Concurrent thread overlap -> ConcurrencyOrTiming
        let mut conc_rec = dummy_record(
            "run_conc_fail",
            "tests/test_race.py::test_counter",
            RunStatus::Fail,
            4,
        );
        conc_rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "expected 2 got 1".to_string(),
            step: Some(4),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let conc_events = vec![
            step_event(1, "T0", EventKind::ThreadStart),
            CanonicalEvent {
                step: 2,
                t: 20,
                tid: "T0".to_string(),
                kind: EventKind::ThreadCreate,
                op: "spawn".to_string(),
                loc: "race.py:5".to_string(),
                res: "T1".to_string(),
                detail: String::new(),
            },
            step_event(3, "T1", EventKind::MemWrite),
            step_event(4, "T0", EventKind::MemRead),
        ];
        let conc_report = classify_triage_observations(&TriageObservations {
            target: conc_rec.target.clone(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: conc_rec,
                events: conc_events,
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        });
        assert_eq!(conc_report.category, TriageCategory::ConcurrencyOrTiming);
        assert!(conc_report
            .next_commands
            .iter()
            .any(|c| c == "rewind inspect where run_conc_fail"));
        assert!(conc_report
            .next_commands
            .iter()
            .any(|c| c.contains("rewind check --all-deterministic --seeds 50")));
        assert!(conc_report
            .next_commands
            .iter()
            .any(|c| c.contains("rewind check --sleep-sweep")));
        assert!(conc_report
            .next_commands
            .iter()
            .any(|c| c == "rewind prove run_conc_fail"));

        // Single-threaded ABI/assertion failure -> DeterministicFailure + audit-classpath
        let mut det_rec = dummy_record(
            "run_det_fail",
            "com.example.AbiTest#testCall",
            RunStatus::Fail,
            3,
        );
        det_rec.runtime = RuntimeKind::Jvm;
        det_rec.failure = Some(FailureInfo {
            kind: "exception".to_string(),
            message: "java.lang.NoSuchMethodError: 'void com.example.Lib.go()'".to_string(),
            step: Some(3),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let det_report = classify_triage_observations(&TriageObservations {
            target: det_rec.target.clone(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: det_rec,
                events: vec![
                    step_event(1, "T0", EventKind::Step),
                    step_event(2, "T0", EventKind::Step),
                    step_event(3, "T0", EventKind::Step),
                ],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        });
        assert_eq!(det_report.category, TriageCategory::DeterministicFailure);
        assert!(det_report
            .next_commands
            .iter()
            .any(|c| c == "rewind inspect where run_det_fail"));
        assert!(det_report
            .next_commands
            .iter()
            .any(|c| c.contains("rewind build classpath")));
    }

    #[test]
    fn triage_uses_prior_runs_for_recommended_verify_seeds_and_detects_external_io() {
        let dir = tempdir().unwrap();
        let target = "tests/test_flaky.py::test_rare";
        let mut prior_runs = Vec::new();
        for i in 0..100 {
            let status = if i == 0 {
                RunStatus::Fail
            } else {
                RunStatus::Pass
            };
            prior_runs.push(dummy_record(&format!("prior_{i}"), target, status, 5));
        }

        let pass_rec = dummy_record("iso_pass", target, RunStatus::Pass, 5);
        let report = classify_triage_observations(&TriageObservations {
            target: target.to_string(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: pass_rec,
                events: vec![step_event(1, "T0", EventKind::Step)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs,
        });
        assert_eq!(report.category, TriageCategory::ConcurrencyOrTiming);
        assert_eq!(report.recommended_verify_seeds, 299);
        assert!(report
            .next_commands
            .iter()
            .any(|c| c.contains("--seeds 299")));

        // ExternalIo failure without explicit log signature -> Infrastructure
        let mut ext_rec = dummy_record("ext_fail", target, RunStatus::Fail, 3);
        ext_rec.fail_on_external_io = true;
        ext_rec.failure = Some(FailureInfo {
            kind: "external_io".to_string(),
            message: "unvirtualized outbound socket".to_string(),
            step: Some(2),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let ext_report = classify_triage_observations(&TriageObservations {
            target: target.to_string(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: ext_rec,
                events: vec![step_event(2, "T0", EventKind::ExternalIo)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        });
        assert_eq!(ext_report.category, TriageCategory::Infrastructure);
    }

    #[test]
    fn triage_priority_order_strict_and_category_display() {
        assert_eq!(TriageCategory::OrderDependency.to_string(), "order_dependency");
        assert_eq!(TriageCategory::Infrastructure.to_string(), "infrastructure");
        assert_eq!(TriageCategory::HarnessError.to_string(), "harness_error");
        assert_eq!(
            TriageCategory::OutsideManagedBoundary.to_string(),
            "outside_managed_boundary"
        );
        assert_eq!(
            TriageCategory::ConcurrencyOrTiming.to_string(),
            "concurrency_or_timing"
        );
        assert_eq!(
            TriageCategory::DeterministicFailure.to_string(),
            "deterministic_failure"
        );

        let dir = tempdir().unwrap();
        let target = "tests/test_prio.py::test_x";

        // 1) HarnessError beats OrderDependency (even when isolated passed & suite has state_leak + harness_error)
        let iso_pass = dummy_record("iso_p", target, RunStatus::Pass, 5);
        let mut suite_harness = dummy_record("suite_h", "tests/test_prio.py", RunStatus::HarnessError, 0);
        suite_harness.failure = Some(FailureInfo {
            kind: "state_leak".to_string(),
            message: "ConnectionRefused".to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });
        let r1 = classify_triage_observations(&TriageObservations {
            target: target.to_string(),
            suite_target: Some("tests/test_prio.py".to_string()),
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 2,
            isolated_run: Some(TriageRunObservation {
                record: iso_pass.clone(),
                events: vec![step_event(1, "T0", EventKind::Step)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: Some(TriageRunObservation {
                record: suite_harness,
                events: Vec::new(),
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        });
        assert_eq!(r1.category, TriageCategory::HarnessError);

        // 2) OrderDependency beats Infrastructure and OutsideManagedBoundary
        let mut suite_leak_zero = dummy_record("suite_leak", "tests/test_prio.py", RunStatus::Fail, 0);
        suite_leak_zero.failure = Some(FailureInfo {
            kind: "state_leak".to_string(),
            message: "static_mutation detected".to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });
        let r2 = classify_triage_observations(&TriageObservations {
            target: target.to_string(),
            suite_target: Some("tests/test_prio.py".to_string()),
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 2,
            isolated_run: Some(TriageRunObservation {
                record: iso_pass,
                events: vec![step_event(1, "T0", EventKind::Step)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: Some(TriageRunObservation {
                record: suite_leak_zero,
                events: vec![CanonicalEvent {
                    step: 1,
                    t: 10,
                    tid: "T0".to_string(),
                    kind: EventKind::Step,
                    op: "ASSERTION_ENTRY".to_string(),
                    loc: String::new(),
                    res: target.to_string(),
                    detail: "state_leak".to_string(),
                }],
                stdout: String::new(),
                stderr: "connect ECONNREFUSED 127.0.0.1:8080".to_string(),
                entropy_reads: 0,
            }),
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        });
        assert_eq!(r2.category, TriageCategory::OrderDependency);

        let r2 = classify_triage_observations(&TriageObservations {
            target: target.to_string(),
            suite_target: Some("tests/test_prio.py".to_string()),
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 2,
            isolated_run: Some(TriageRunObservation {
                record: dummy_record("solo", target, RunStatus::Fail, 3),
                events: vec![step_event(1, "T0", EventKind::Step)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: Some(TriageRunObservation {
                record: dummy_record("suite", target, RunStatus::Pass, 4),
                events: vec![CanonicalEvent {
                    step: 1,
                    t: 10,
                    tid: "T0".to_string(),
                    kind: EventKind::Step,
                    op: "ASSERTION_ENTRY".to_string(),
                    loc: String::new(),
                    res: target.to_string(),
                    detail: String::new(),
                }],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        });
        assert_eq!(r2.category, TriageCategory::OrderDependency);

        assert!(r2.diagnostics.iter().any(|d| d.contains("Brittle")));
        // 3) Infrastructure beats OutsideManagedBoundary (e.g., exit 137 / wall_timeout with steps == 0)
        let mut infra_zero = dummy_record("infra_0", target, RunStatus::Timeout, 0);
        infra_zero.exit_code = 137;
        infra_zero.failure = Some(FailureInfo {
            kind: "wall_timeout".to_string(),
            message: "killed".to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });
        let r3 = classify_triage_observations(&TriageObservations {
            target: target.to_string(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: infra_zero,
                events: Vec::new(),
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        });
        assert_eq!(r3.category, TriageCategory::Infrastructure);
        assert_eq!(
            TriageCategory::EnvironmentFailure.to_string(),
            "environment_failure"
        );
        assert_eq!(
            TriageCategory::StatisticalHypothesis.to_string(),
            "statistical_hypothesis"
        );
    }

    #[test]
    fn triage_classifies_statistical_hypothesis_via_live_entropy_probes_and_offline_log() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        // Live target: baseline + schedule probes (seed 1, 2, seedEntropy=false) fail with
        // statistical_assertion and manifest.entropyReads > 0; entropy probes (seed 1, 2,
        // seedEntropy=true) flip (seed 1 passes, seed 2 fails).
        let adapter = ScriptedTriageAdapter::new(
            r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")
seed_entropy=$(sed -n 's/.*"seedEntropy": *\([a-z]*\).*/\1/p' "$cfg")

cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"RANDOM","op":"random.random","loc":"stat.py:4","res":"","detail":""}
EOF
cat > "$run_dir/manifest.json" <<EOF
{"schemaVersion":"rewind-manifest/v1","entropyReads":8}
EOF

if [ "$seed_entropy" = "true" ] && [ "$seed" = "1" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
  exit 0
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion","message":"AssertionError: chi-square p-value 0.008 < 0.01","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi
"#,
        );

        let target = "tests/test_stats.py::test_distribution";
        let req = TriageRequest::new(base_test_req(target), dir.path().to_path_buf());
        let report = run_triage(&store, &adapter, &req).unwrap();

        assert_eq!(report.category, TriageCategory::StatisticalHypothesis);
        assert_eq!(report.runs_executed, 5); // 1 baseline + 2 schedule + 2 entropy
        assert_eq!(report.recommended_verify_seeds, 0);
        assert!(report.summary.contains("1 - (1 - alpha)^N") || report.summary.contains("alpha"));
        assert!(report
            .diagnostics
            .iter()
            .any(|d| d.contains("1 - (1 - alpha)^N")));
        assert!(
            !report.next_commands.iter().any(|c| {
                c.contains("rewind check --all-deterministic")
                    || c.contains("rewind check --seeds")
                    || c.contains("--sleep-sweep")
                    || c.contains("rewind prove")
            }),
            "statistical triage must suppress schedule seed-search recommendations: {:?}",
            report.next_commands
        );

        // Offline statistical log fixture (no live runs) -> StatisticalHypothesis
        let offline = classify_triage_observations(&TriageObservations {
            target: "tests/test_mc.py::test_monte_carlo".to_string(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 0,
            isolated_run: None,
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: Some((
                "ci.log".to_string(),
                "FAILED tests/test_mc.py::test_monte_carlo - AssertionError: Monte Carlo estimate outside tolerance (p-value=0.02)\n".to_string(),
            )),
            prior_runs: Vec::new(),
        });
        assert_eq!(offline.category, TriageCategory::StatisticalHypothesis);
        assert_eq!(offline.recommended_verify_seeds, 0);
        assert!(!offline.next_commands.iter().any(|c| {
            c.contains("rewind check --all-deterministic")
                || c.contains("rewind check --seeds")
                || c.contains("--sleep-sweep")
                || c.contains("rewind prove")
        }));
    }

    #[test]
    fn triage_classifies_bind_collision_as_environment_failure_and_filters_prior_runs() {
        let dir = tempdir().unwrap();
        let mut bind_rec = dummy_record(
            "bind_01",
            "com.example.ServerTest#testBind",
            RunStatus::Fail,
            2,
        );
        bind_rec.failure = Some(FailureInfo {
            kind: "bind_collision".to_string(),
            message: "java.net.BindException: Address already in use".to_string(),
            step: Some(2),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });

        let report = classify_triage_observations(&TriageObservations {
            target: bind_rec.target.clone(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: bind_rec,
                events: vec![step_event(1, "T0", EventKind::Step)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        });
        assert_eq!(report.category, TriageCategory::EnvironmentFailure);
        assert_eq!(report.recommended_verify_seeds, 0);
        assert!(!report.next_commands.iter().any(|c| {
            c.contains("--seeds")
                || c.contains("--all-deterministic")
                || c.contains("--sleep-sweep")
                || c.contains("rewind prove")
        }));

        // Prior runs with many HarnessError entries must not inflate/dilute recommended_verify_seeds.
        let target = "tests/test_prior.py::test_bug";
        let mut prior = Vec::new();
        for i in 0..10 {
            prior.push(dummy_record(&format!("p_{i}"), target, RunStatus::Pass, 2));
        }
        for i in 0..10 {
            prior.push(dummy_record(&format!("f_{i}"), target, RunStatus::Fail, 2));
        }
        for i in 0..200 {
            prior.push(dummy_record(&format!("h_{i}"), target, RunStatus::HarnessError, 0));
        }
        // Valid runs: 10 pass + 10 fail => p_hat = 0.5 => recommended_verify_seeds = 200 (not inflated by 200 harness errors)
        assert_eq!(compute_prior_recommended_seeds(target, &prior), 200);
    }

    #[test]
    fn triage_classifies_step_budget_exhausted_without_prove_recommendation() {
        let dir = tempdir().unwrap();
        let mut budget_rec = dummy_record(
            "budget_01",
            "tests/test_long.py::test_step_limit",
            RunStatus::Timeout,
            100_000,
        );
        budget_rec.granularity = "full".to_string();
        budget_rec.max_steps = 100_000;
        budget_rec.failure = Some(FailureInfo {
            kind: "step_budget_exhausted".to_string(),
            message: "max_steps exceeded (100000)".to_string(),
            step: Some(100_000),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });

        let report = classify_triage_observations(&TriageObservations {
            target: budget_rec.target.clone(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: budget_rec,
                events: vec![
                    step_event(1, "T0", EventKind::Step),
                    step_event(2, "T1", EventKind::Step),
                ],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        });

        assert_eq!(report.category, TriageCategory::StepBudgetExhausted);
        assert_eq!(report.recommended_verify_seeds, 0);
        assert!(
            !report.next_commands.iter().any(|c| {
                c.contains("rewind prove")
                    || c.contains("rewind check --all-deterministic")
                    || c.contains("rewind check --seeds")
            }),
            "step_budget_exhausted must never recommend rewind prove or seed sweeps: {:?}",
            report.next_commands
        );
        assert!(
            report
                .next_commands
                .iter()
                .any(|c| c.contains("--granularity sync")),
            "{:?}",
            report.next_commands
        );
        assert!(
            report
                .next_commands
                .iter()
                .any(|c| c.contains("--max-steps 200000")),
            "{:?}",
            report.next_commands
        );
        assert!(
            report
                .next_commands
                .iter()
                .any(|c| c.contains("rewind inspect where budget_01")),
            "{:?}",
            report.next_commands
        );

        // When already at `sync` granularity, omit redundant `--granularity sync` and still recommend higher `--max-steps`.
        let mut sync_rec = dummy_record(
            "budget_02",
            "tests/test_long.py::test_step_limit",
            RunStatus::Timeout,
            50_000,
        );
        sync_rec.granularity = "sync".to_string();
        sync_rec.max_steps = 50_000;
        sync_rec.failure = Some(FailureInfo {
            kind: "timeout".to_string(),
            message: "max_steps exceeded".to_string(),
            step: Some(50_000),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let sync_report = classify_triage_observations(&TriageObservations {
            target: sync_rec.target.clone(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 1,
            isolated_run: Some(TriageRunObservation {
                record: sync_rec,
                events: Vec::new(),
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        });
        assert_eq!(sync_report.category, TriageCategory::StepBudgetExhausted);
        assert!(!sync_report
            .next_commands
            .iter()
            .any(|c| c.contains("rewind prove") || c.contains("--granularity sync")));
        assert!(sync_report
            .next_commands
            .iter()
            .any(|c| c.contains("--max-steps 100000")));
    }

    #[test]
    fn ab_rust_06_triage_order_seeds_probes_from_1_through_full_requested_count_with_early_exit() {
        let dir = tempdir().unwrap();

        let make_seed_adapter = |fail_on_seed: Option<u64>| {
            let cond = match fail_on_seed {
                Some(s) => format!(r#"[ -n "$order_seed" ] && [ "$order_seed" -eq {s} ]"#),
                None => "false".to_string(),
            };
            ScriptedTriageAdapter::new(&format!(
                r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
order_seed=$(sed -n 's/.*"testOrderSeed": *\([0-9]*\).*/\1/p' "$cfg")

cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"suite.py:1","res":"","detail":""}}
EOF

if {cond}; then
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{{"kind":"assertion","message":"order sensitive","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}}
EOF
  exit 0
fi
"#
            ))
        };

        // 1. `order_seeds = 0` skips order probing (baseline only).
        let store0 = RunStore::new(dir.path().join("runs_0"));
        let adapter0 = make_seed_adapter(Some(1));
        let mut req0 = TriageRequest::new(base_test_req("tests/test_suite.py"), dir.path().to_path_buf());
        req0.order_seeds = 0;
        let rep0 = run_triage(&store0, &adapter0, &req0).unwrap();
        assert_eq!(rep0.runs_executed, 1);
        assert!(!rep0.order_dependent);

        // 2. `order_seeds = 1` runs seed 1 and detects order dependency (no silent `> 1` gate).
        let store1 = RunStore::new(dir.path().join("runs_1"));
        let adapter1 = make_seed_adapter(Some(1));
        let mut req1 = TriageRequest::new(base_test_req("tests/test_suite.py"), dir.path().to_path_buf());
        req1.order_seeds = 1;
        let rep1 = run_triage(&store1, &adapter1, &req1).unwrap();
        assert_eq!(rep1.runs_executed, 2);
        assert_eq!(rep1.category, TriageCategory::OrderDependency);
        assert!(rep1.order_dependent);

        // 3. `order_seeds = 5` iterates beyond 3 and detects order dependency on seed 5.
        let store5_flip = RunStore::new(dir.path().join("runs_5_flip"));
        let adapter5_flip = make_seed_adapter(Some(5));
        let mut req5 = TriageRequest::new(base_test_req("tests/test_suite.py"), dir.path().to_path_buf());
        req5.order_seeds = 5;
        let rep5_flip = run_triage(&store5_flip, &adapter5_flip, &req5).unwrap();
        assert_eq!(rep5_flip.runs_executed, 6);
        assert_eq!(rep5_flip.category, TriageCategory::OrderDependency);
        assert!(rep5_flip.order_dependent);

        // 4. `order_seeds = 5` runs all 5 probes when no flip occurs.
        let store5_all_pass = RunStore::new(dir.path().join("runs_5_pass"));
        let adapter5_all_pass = make_seed_adapter(None);
        let rep5_pass = run_triage(&store5_all_pass, &adapter5_all_pass, &req5).unwrap();
        assert_eq!(rep5_pass.runs_executed, 6);
        assert!(!rep5_pass.order_dependent);

        // 5. `order_seeds = 5` still terminates early as soon as seed 2 flips.
        let store5_early = RunStore::new(dir.path().join("runs_5_early"));
        let adapter5_early = make_seed_adapter(Some(2));
        let rep5_early = run_triage(&store5_early, &adapter5_early, &req5).unwrap();
        assert_eq!(rep5_early.runs_executed, 3);
        assert_eq!(rep5_early.category, TriageCategory::OrderDependency);
        assert!(rep5_early.order_dependent);
    }

    #[test]
    fn ac_rust_02_order_comparisons_exclude_step_budget_exhausted_and_censored_outcomes() {
        let dir = tempdir().unwrap();

        // 1. Offline classifier: StepBudgetExhausted / TargetNotReached / EnvironmentFailure in
        //    order_runs or suite_run must NOT trigger OrderDependency against TargetPass or TargetFailure.
        let mut budget_rec = dummy_record("ord_budget", "tests/test_suite.py", RunStatus::Timeout, 200);
        budget_rec.max_steps = 200;
        budget_rec.failure = Some(FailureInfo {
            kind: "step_budget_exhausted".to_string(),
            message: "max_steps exceeded".to_string(),
            step: Some(200),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let mut not_reached_pass =
            dummy_record("ord_nr_pass", "tests/test_suite.py", RunStatus::Pass, 5);
        not_reached_pass.target_reached = Some(false);
        let mut env_fail = dummy_record("ord_env", "tests/test_suite.py", RunStatus::Fail, 3);
        env_fail.failure = Some(FailureInfo {
            kind: "bind_collision".to_string(),
            message: "Address already in use".to_string(),
            step: Some(3),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });

        let order_censored_obs = TriageObservations {
            target: "tests/test_suite.py".to_string(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 4,
            isolated_run: Some(TriageRunObservation {
                record: dummy_record("iso_pass", "tests/test_suite.py", RunStatus::Pass, 5),
                events: vec![step_event(1, "T0", EventKind::Step)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: None,
            order_runs: vec![
                TriageRunObservation {
                    record: budget_rec.clone(),
                    events: vec![step_event(1, "T0", EventKind::Step)],
                    stdout: String::new(),
                    stderr: String::new(),
                    entropy_reads: 0,
                },
                TriageRunObservation {
                    record: not_reached_pass.clone(),
                    events: vec![step_event(1, "T0", EventKind::Step)],
                    stdout: String::new(),
                    stderr: String::new(),
                    entropy_reads: 0,
                },
            ],
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        };
        let rep_censored = classify_triage_observations(&order_censored_obs);
        assert_ne!(rep_censored.category, TriageCategory::OrderDependency);
        assert!(!rep_censored.order_dependent);
        assert_eq!(rep_censored.category, TriageCategory::StepBudgetExhausted);

        // Suite StepBudgetExhausted vs isolated TargetPass, and isolated StepBudgetExhausted vs suite TargetPass
        // must both avoid false OrderDependency.
        let suite_budget_obs = TriageObservations {
            target: "tests/test_a.py::test_x".to_string(),
            suite_target: Some("tests/test_a.py".to_string()),
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 2,
            isolated_run: Some(TriageRunObservation {
                record: dummy_record("iso_p", "tests/test_a.py::test_x", RunStatus::Pass, 5),
                events: vec![step_event(1, "T0", EventKind::Step)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: Some(TriageRunObservation {
                record: budget_rec.clone(),
                events: vec![step_event(1, "T0", EventKind::Step)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        };
        let rep_suite_budget = classify_triage_observations(&suite_budget_obs);
        assert_ne!(rep_suite_budget.category, TriageCategory::OrderDependency);
        assert!(!rep_suite_budget.order_dependent);

        let iso_budget_obs = TriageObservations {
            target: "tests/test_a.py::test_x".to_string(),
            suite_target: Some("tests/test_a.py".to_string()),
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 2,
            isolated_run: Some(TriageRunObservation {
                record: budget_rec,
                events: vec![step_event(1, "T0", EventKind::Step)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            suite_run: Some(TriageRunObservation {
                record: dummy_record("suite_p", "tests/test_a.py", RunStatus::Pass, 5),
                events: vec![step_event(1, "T0", EventKind::Step)],
                stdout: String::new(),
                stderr: String::new(),
                entropy_reads: 0,
            }),
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: None,
            prior_runs: Vec::new(),
        };
        let rep_iso_budget = classify_triage_observations(&iso_budget_obs);
        assert_ne!(rep_iso_budget.category, TriageCategory::OrderDependency);
        assert!(!rep_iso_budget.order_dependent);

        // 2. Live run_triage: censored seed 1 (StepBudgetExhausted) must NOT trigger early
        //    termination or false disagreement; seed 2 still runs, and if seed 2 is TargetFailure
        //    it detects OrderDependency; if all remaining pass, it classifies StepBudgetExhausted.
        let store_no_flip = RunStore::new(dir.path().join("runs_censored_no_flip"));
        let adapter_no_flip = ScriptedTriageAdapter::new(
            r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
order_seed=$(sed -n 's/.*"testOrderSeed": *\([0-9]*\).*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"suite.py:1","res":"","detail":""}
EOF
if [ -n "$order_seed" ] && [ "$order_seed" -eq 1 ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"timeout","exitCode":1,"steps":200,"virtualTimeNs":10,"failure":{"kind":"step_budget_exhausted","message":"max_steps exceeded","step":200,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
  exit 0
fi
"#,
        );
        let mut req = TriageRequest::new(base_test_req("tests/test_suite.py"), dir.path().to_path_buf());
        req.order_seeds = 3;
        let rep_live_censored = run_triage(&store_no_flip, &adapter_no_flip, &req).unwrap();
        assert_eq!(rep_live_censored.runs_executed, 4); // baseline + seeds 1, 2, 3 (no early exit on seed 1)
        assert_ne!(rep_live_censored.category, TriageCategory::OrderDependency);
        assert!(!rep_live_censored.order_dependent);
        assert_eq!(rep_live_censored.category, TriageCategory::StepBudgetExhausted);

        let store_seed2_fail = RunStore::new(dir.path().join("runs_censored_then_fail"));
        let adapter_seed2_fail = ScriptedTriageAdapter::new(
            r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
order_seed=$(sed -n 's/.*"testOrderSeed": *\([0-9]*\).*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"suite.py:1","res":"","detail":""}
EOF
if [ -n "$order_seed" ] && [ "$order_seed" -eq 1 ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"timeout","exitCode":1,"steps":200,"virtualTimeNs":10,"failure":{"kind":"step_budget_exhausted","message":"max_steps exceeded","step":200,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
elif [ -n "$order_seed" ] && [ "$order_seed" -eq 2 ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion","message":"real failure on seed 2","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
  exit 0
fi
"#,
        );
        let rep_live_seed2 = run_triage(&store_seed2_fail, &adapter_seed2_fail, &req).unwrap();
        assert_eq!(rep_live_seed2.runs_executed, 3); // baseline + seed 1 (budget) + seed 2 (TargetFailure -> break)
        assert_eq!(rep_live_seed2.category, TriageCategory::OrderDependency);
        assert!(rep_live_seed2.order_dependent);
    }

    #[test]
    fn ac_rust_03_suite_tests_len_gt_1_runs_order_probes_despite_punctuation() {
        let dir = tempdir().unwrap();

        for (label, joined, tests) in [
            (
                "pytest_colons",
                "tests/test_a.py::test_1 tests/test_a.py::test_2",
                vec![
                    "tests/test_a.py::test_1".to_string(),
                    "tests/test_a.py::test_2".to_string(),
                ],
            ),
            (
                "jvm_hashes",
                "com.example.Suite#testOne com.example.Suite#testTwo",
                vec![
                    "com.example.Suite#testOne".to_string(),
                    "com.example.Suite#testTwo".to_string(),
                ],
            ),
        ] {
            let store = RunStore::new(dir.path().join(label));
            let adapter = ScriptedTriageAdapter::new(
                r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
order_seed=$(sed -n 's/.*"testOrderSeed": *\([0-9]*\).*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"suite.py:1","res":"","detail":""}
EOF
if [ -n "$order_seed" ] && [ "$order_seed" -eq 2 ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion","message":"order flip","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
  exit 0
fi
"#,
            );
            let mut req = TriageRequest::new(base_test_req(joined), dir.path().to_path_buf());
            req.suite_tests = tests.clone();
            req.order_seeds = 3;

            let report = run_triage(&store, &adapter, &req).unwrap();
            assert_eq!(report.category, TriageCategory::OrderDependency, "{label}");
            assert!(report.order_dependent, "{label}");
            assert_eq!(report.runs_executed, 3, "{label}");
            assert!(
                report
                    .next_commands
                    .iter()
                    .any(|c| c == &format!("rewind bisect order -- {}", tests.join(" "))),
                "{label}: {:?}",
                report.next_commands
            );
        }
    }

    #[test]
    fn ac_rust_04_triage_tracks_victim_presence_separately_and_treats_absent_victim_inconclusive() {
        let dir = tempdir().unwrap();
        let target = "com.example.VictimTest#v";
        let assertion = |res: &str, detail: &str| CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "ASSERTION_ENTRY".to_string(),
            loc: String::new(),
            res: res.to_string(),
            detail: detail.to_string(),
        };

        // 1. Pollution comparison: isolated passed, suite failed, ASSERTION_ENTRY exists for
        //    another test while victim is ABSENT -> inconclusive (NOT OrderDependency).
        let mut poll_absent_obs =
            single_run_obs(dummy_record("iso_p", target, RunStatus::Pass, 3), dir.path());
        poll_absent_obs.suite_target = Some("com.example.Suite".to_string());
        poll_absent_obs.runs_executed = 2;
        poll_absent_obs.suite_run = Some(TriageRunObservation {
            record: dummy_record("suite_f", "com.example.Suite", RunStatus::Fail, 3),
            events: vec![assertion("com.example.OtherTest#o", "java.lang.AssertionError")],
            stdout: String::new(),
            stderr: String::new(),
            entropy_reads: 0,
        });
        let poll_absent_rep = classify_triage_observations(&poll_absent_obs);
        assert_ne!(poll_absent_rep.category, TriageCategory::OrderDependency);
        assert!(!poll_absent_rep.order_dependent);
        assert!(poll_absent_rep
            .diagnostics
            .iter()
            .any(|d| d.contains("inconclusive") && d.contains("victim absent")));

        // 2. Brittle comparison: isolated failed, suite passed, ASSERTION_ENTRY exists for
        //    another test while victim is ABSENT -> inconclusive (NOT OrderDependency).
        let mut brittle_absent_obs =
            single_run_obs(dummy_record("iso_f", target, RunStatus::Fail, 3), dir.path());
        brittle_absent_obs.suite_target = Some("com.example.Suite".to_string());
        brittle_absent_obs.runs_executed = 2;
        brittle_absent_obs.suite_run = Some(TriageRunObservation {
            record: dummy_record("suite_p", "com.example.Suite", RunStatus::Pass, 3),
            events: vec![assertion("com.example.OtherTest#o", "")],
            stdout: String::new(),
            stderr: String::new(),
            entropy_reads: 0,
        });
        let brittle_absent_rep = classify_triage_observations(&brittle_absent_obs);
        assert_ne!(brittle_absent_rep.category, TriageCategory::OrderDependency);
        assert!(!brittle_absent_rep.order_dependent);
        assert!(brittle_absent_rep
            .diagnostics
            .iter()
            .any(|d| d.contains("inconclusive") && d.contains("victim absent")));

        // 3. Brittle comparison: when ASSERTION_ENTRY records victim passing in suite -> OrderDependency.
        let mut brittle_present_obs = brittle_absent_obs;
        brittle_present_obs.suite_run.as_mut().unwrap().events = vec![
            assertion("com.example.OtherTest#o", ""),
            assertion(target, ""),
        ];
        let brittle_present_rep = classify_triage_observations(&brittle_present_obs);
        assert_eq!(brittle_present_rep.category, TriageCategory::OrderDependency);
        assert!(brittle_present_rep.order_dependent);

        // 4. Unattributed empty-res ASSERTION_ENTRY markers in a multi-test suite lack
        //    affirmative victim attribution and must be treated as inconclusive.
        let mut unattr_obs =
            single_run_obs(dummy_record("iso_p2", target, RunStatus::Pass, 3), dir.path());
        unattr_obs.suite_target = Some("com.example.Suite".to_string());
        unattr_obs.runs_executed = 2;
        unattr_obs.suite_run = Some(TriageRunObservation {
            record: dummy_record("suite_f2", "com.example.Suite", RunStatus::Fail, 3),
            events: vec![assertion("", "")],
            stdout: String::new(),
            stderr: String::new(),
            entropy_reads: 0,
        });
        let unattr_rep = classify_triage_observations(&unattr_obs);
        assert_ne!(unattr_rep.category, TriageCategory::OrderDependency);
        assert_ne!(unattr_rep.category, TriageCategory::DeterministicFailure);
        assert!(!unattr_rep.order_dependent);
        assert!(unattr_rep
            .diagnostics
            .iter()
            .any(|d| d.contains("inconclusive")));
    }

    #[test]
    fn ad_rust_05_triage_distinguishes_pytest_parametrized_ids_with_parentheses() {
        let dir = tempdir().unwrap();
        let case1 = "test_demo.py::test_value[case(1)]";
        let case2 = "test_demo.py::test_value[case(2)]";
        let assertion = |res: &str, detail: &str| CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "ASSERTION_ENTRY".to_string(),
            loc: String::new(),
            res: res.to_string(),
            detail: detail.to_string(),
        };

        // Sibling parametrized node `[case(1)]` failing in suite must NOT match victim `[case(2)]`.
        let mut mismatch_obs =
            single_run_obs(dummy_record("iso_p", case2, RunStatus::Pass, 3), dir.path());
        mismatch_obs.suite_target = Some("test_demo.py".to_string());
        mismatch_obs.runs_executed = 2;
        mismatch_obs.suite_run = Some(TriageRunObservation {
            record: dummy_record("suite_f", "test_demo.py", RunStatus::Fail, 3),
            events: vec![assertion(case1, "AssertionError")],
            stdout: String::new(),
            stderr: String::new(),
            entropy_reads: 0,
        });
        let mismatch_rep = classify_triage_observations(&mismatch_obs);
        assert_ne!(mismatch_rep.category, TriageCategory::OrderDependency);
        assert!(!mismatch_rep.order_dependent);
        assert!(mismatch_rep
            .diagnostics
            .iter()
            .any(|d| d.contains("victim absent")));

        // Exact victim `[case(2)]` failing in suite confirms OrderDependency.
        let mut match_obs = mismatch_obs;
        match_obs.suite_run.as_mut().unwrap().events = vec![assertion(case2, "AssertionError")];
        let match_rep = classify_triage_observations(&match_obs);
        assert_eq!(match_rep.category, TriageCategory::OrderDependency);
        assert!(match_rep.order_dependent);
    }

    #[test]
    fn af_rust_06_triage_rejects_brittle_when_isolated_per_test_records_victim_passing() {
        let dir = tempdir().unwrap();
        let target = "com.example.VictimTest#v";
        let assertion = |res: &str, detail: &str| CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "ASSERTION_ENTRY".to_string(),
            loc: String::new(),
            res: res.to_string(),
            detail: detail.to_string(),
        };

        // 1. Direct unit check of `compare_suite_victim_brittle`.
        let iso_victim_passed = Some(VictimAssertionState {
            has_per_test_entries: true,
            victim_present: true,
            victim_failed: Some(false),
        });
        let suite_victim_passed = Some(VictimAssertionState {
            has_per_test_entries: true,
            victim_present: true,
            victim_failed: Some(false),
        });
        assert_eq!(
            compare_suite_victim_brittle(iso_victim_passed, suite_victim_passed),
            SuiteVictimComparison::Inconclusive
        );
        assert_eq!(
            compare_suite_victim_brittle(iso_victim_passed, None),
            SuiteVictimComparison::Inconclusive
        );

        // 2. End-to-end `classify_triage_observations`: isolated aggregate failed (e.g. teardown
        //    hook crash) while `ASSERTION_ENTRY` explicitly recorded `target` passing, and suite
        //    passed -> MUST NOT classify as `OrderDependency` (must record inconclusive diagnostic).
        let mut obs =
            single_run_obs(dummy_record("iso_f_pass_entry", target, RunStatus::Fail, 3), dir.path());
        obs.isolated_run.as_mut().unwrap().events = vec![assertion(target, "")];
        obs.suite_target = Some("com.example.Suite".to_string());
        obs.runs_executed = 2;
        obs.suite_run = Some(TriageRunObservation {
            record: dummy_record("suite_p", "com.example.Suite", RunStatus::Pass, 3),
            events: vec![assertion("com.example.OtherTest#o", ""), assertion(target, "")],
            stdout: String::new(),
            stderr: String::new(),
            entropy_reads: 0,
        });
        let rep = classify_triage_observations(&obs);
        assert_ne!(rep.category, TriageCategory::OrderDependency);
        assert!(!rep.order_dependent);
        assert!(rep
            .diagnostics
            .iter()
            .any(|d| d.contains("inconclusive") && d.contains("passing in the isolated run")));

        // 3. When isolated per-test entry explicitly records `target` FAILING and suite passes ->
        //    brittle `OrderDependency` IS confirmed.
        let mut confirmed_obs = obs;
        confirmed_obs.isolated_run.as_mut().unwrap().events =
            vec![assertion(target, "java.lang.AssertionError")];
        let confirmed_rep = classify_triage_observations(&confirmed_obs);
        assert_eq!(confirmed_rep.category, TriageCategory::OrderDependency);
        assert!(confirmed_rep.order_dependent);
    }

    #[test]
    fn ag_rust_04_target_not_reached_and_instrumentation_abort_never_become_deterministic_failure() {
        let dir = tempdir().unwrap();

        // 1. Python "0 tests collected" (`TargetNotReached`) with `steps > 0` and `replayable = true`:
        //    previously fell through to `DeterministicFailure`!
        let mut zero_collected = dummy_record(
            "run_zero_collected",
            "tests/test_missing.py::test_typo",
            RunStatus::Fail,
            2,
        );
        zero_collected.failure = Some(FailureInfo {
            kind: "no_tests_executed".to_string(),
            message: "0 tests collected".to_string(),
            step: Some(2),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        assert_eq!(
            classify_outcome(&zero_collected),
            OutcomeClass::TargetNotReached
        );
        let rep_nr = classify_triage_observations(&single_run_obs(zero_collected, dir.path()));
        assert_eq!(rep_nr.category, TriageCategory::HarnessError);
        assert!(!rep_nr
            .next_commands
            .iter()
            .any(|c| c.contains("--seeds") || c.contains("rewind prove")));

        // 2. `status: Pass` with `target_reached: Some(false)` and `steps > 0`:
        //    must classify as HarnessError (TargetNotReached), never "Baseline passed cleanly -> ConcurrencyOrTiming".
        let mut pass_not_reached = dummy_record(
            "run_pass_nr",
            "tests/test_missing.py::test_typo",
            RunStatus::Pass,
            3,
        );
        pass_not_reached.target_reached = Some(false);
        assert_eq!(
            classify_outcome(&pass_not_reached),
            OutcomeClass::TargetNotReached
        );
        let rep_pass_nr =
            classify_triage_observations(&single_run_obs(pass_not_reached, dir.path()));
        assert_eq!(rep_pass_nr.category, TriageCategory::HarnessError);

        // 3. `InstrumentationAbort` (`RunStatus::Error` with `steps > 0` and `replayable = true`):
        //    must classify as OutsideManagedBoundary, never DeterministicFailure.
        let mut inst_err = dummy_record(
            "run_inst_err",
            "com.example.AppTest#testRun",
            RunStatus::Error,
            4,
        );
        inst_err.runtime = RuntimeKind::Jvm;
        inst_err.failure = Some(FailureInfo {
            kind: "scheduler_abort".to_string(),
            message: "agent aborted".to_string(),
            step: Some(4),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        assert_eq!(
            classify_outcome(&inst_err),
            OutcomeClass::InstrumentationAbort
        );
        let rep_err = classify_triage_observations(&single_run_obs(inst_err, dir.path()));
        assert_eq!(rep_err.category, TriageCategory::OutsideManagedBoundary);

        // 4. `RunStatus::Divergence` with `steps > 0` and `replayable = true` -> InstrumentationAbort,
        //    must classify as OutsideManagedBoundary, never ConcurrencyOrTiming or DeterministicFailure.
        let mut div_rec = dummy_record(
            "run_div",
            "com.example.AppTest#testRun",
            RunStatus::Divergence,
            5,
        );
        div_rec.runtime = RuntimeKind::Jvm;
        assert_eq!(
            classify_outcome(&div_rec),
            OutcomeClass::InstrumentationAbort
        );
        let rep_div = classify_triage_observations(&single_run_obs(div_rec, dir.path()));
        assert_eq!(rep_div.category, TriageCategory::OutsideManagedBoundary);

        // 5. Probe TargetNotReached when isolated passed -> must NOT fall through to ConcurrencyOrTiming.
        let mut probe_nr_obs = single_run_obs(
            dummy_record("iso_p", "tests/test_suite.py", RunStatus::Pass, 5),
            dir.path(),
        );
        let mut order_nr = dummy_record("ord_nr", "tests/test_suite.py", RunStatus::Fail, 1);
        order_nr.target_reached = Some(false);
        probe_nr_obs.order_runs.push(TriageRunObservation {
            record: order_nr,
            events: Vec::new(),
            stdout: String::new(),
            stderr: String::new(),
            entropy_reads: 0,
        });
        let rep_probe_nr = classify_triage_observations(&probe_nr_obs);
        assert_eq!(rep_probe_nr.category, TriageCategory::HarnessError);
    }

    #[test]
    fn ah_rust_02_refuted_or_unattributed_suite_failure_never_blames_passing_victim() {
        let dir = tempdir().unwrap();
        let target = "com.example.VictimTest#v";
        let assertion = |res: &str, detail: &str| CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "ASSERTION_ENTRY".to_string(),
            loc: String::new(),
            res: res.to_string(),
            detail: detail.to_string(),
        };

        // 1. Isolated VictimTest#v passes; suite OtherTest#o fails (Refuted).
        //    Must NOT blame VictimTest#v as DeterministicFailure or ConcurrencyOrTiming with
        //    suite failure summary / failing_run_id.
        let mut suite_rec = dummy_record("suite_other_fail", "com.example.Suite", RunStatus::Fail, 5);
        suite_rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "OtherTest failed".to_string(),
            step: Some(4),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let mut obs_refuted =
            single_run_obs(dummy_record("iso_pass", target, RunStatus::Pass, 3), dir.path());
        obs_refuted.suite_target = Some("com.example.Suite".to_string());
        obs_refuted.runs_executed = 2;
        obs_refuted.suite_run = Some(TriageRunObservation {
            record: suite_rec.clone(),
            events: vec![
                assertion("com.example.OtherTest#o", "java.lang.AssertionError"),
                assertion(target, ""),
                step_event(1, "T0", EventKind::Step),
                step_event(2, "T1", EventKind::Step),
            ],
            stdout: String::new(),
            stderr: String::new(),
            entropy_reads: 0,
        });
        let rep_refuted = classify_triage_observations(&obs_refuted);
        assert_ne!(rep_refuted.category, TriageCategory::OrderDependency);
        assert_ne!(rep_refuted.category, TriageCategory::DeterministicFailure);
        assert!(!rep_refuted.order_dependent);
        assert_eq!(rep_refuted.failing_run_id, None, "{rep_refuted:?}");
        assert!(!rep_refuted.summary.contains("OtherTest failed"), "{rep_refuted:?}");
        assert!(!rep_refuted.summary.contains("exhibits concurrency"), "{rep_refuted:?}");
        assert!(rep_refuted.summary.contains("passed cleanly"), "{rep_refuted:?}");
        assert!(!rep_refuted
            .next_commands
            .iter()
            .any(|c| c.contains("suite_other_fail")));

        // 2. Same when suite failure lacks victim attribution (Inconclusive).
        let mut obs_unattr = obs_refuted;
        obs_unattr.suite_run.as_mut().unwrap().events = vec![step_event(1, "T0", EventKind::Step)];
        let rep_unattr = classify_triage_observations(&obs_unattr);
        assert_ne!(rep_unattr.category, TriageCategory::OrderDependency);
        assert_ne!(rep_unattr.category, TriageCategory::DeterministicFailure);
        assert_eq!(rep_unattr.failing_run_id, None, "{rep_unattr:?}");
        assert!(!rep_unattr.summary.contains("OtherTest failed"), "{rep_unattr:?}");
        assert!(rep_unattr.summary.contains("passed cleanly"), "{rep_unattr:?}");
    }

    #[test]
    fn ah_rust_03_suite_comparisons_require_affirmative_victim_evidence_and_handle_unreadable_events() {
        let dir = tempdir().unwrap();
        let target = "com.example.VictimTest#v";
        let no_entries = Some(VictimAssertionState {
            has_per_test_entries: false,
            victim_present: false,
            victim_failed: None,
        });
        let victim_absent = Some(VictimAssertionState {
            has_per_test_entries: true,
            victim_present: false,
            victim_failed: None,
        });
        let victim_pass = Some(VictimAssertionState {
            has_per_test_entries: true,
            victim_present: true,
            victim_failed: Some(false),
        });
        let victim_fail = Some(VictimAssertionState {
            has_per_test_entries: true,
            victim_present: true,
            victim_failed: Some(true),
        });

        // 1. Direct unit checks: missing ASSERTION_ENTRY or None -> Inconclusive (never Confirmed).
        assert_eq!(
            compare_suite_victim_pollution(no_entries, no_entries),
            SuiteVictimComparison::Inconclusive
        );
        assert_eq!(
            compare_suite_victim_pollution(no_entries, None),
            SuiteVictimComparison::Inconclusive
        );
        assert_eq!(
            compare_suite_victim_pollution(no_entries, victim_absent),
            SuiteVictimComparison::Inconclusive
        );
        assert_eq!(
            compare_suite_victim_pollution(no_entries, victim_pass),
            SuiteVictimComparison::Refuted
        );
        assert_eq!(
            compare_suite_victim_pollution(no_entries, victim_fail),
            SuiteVictimComparison::Confirmed
        );

        assert_eq!(
            compare_suite_victim_brittle(no_entries, no_entries),
            SuiteVictimComparison::Inconclusive
        );
        assert_eq!(
            compare_suite_victim_brittle(no_entries, None),
            SuiteVictimComparison::Inconclusive
        );
        assert_eq!(
            compare_suite_victim_brittle(no_entries, victim_absent),
            SuiteVictimComparison::Inconclusive
        );
        assert_eq!(
            compare_suite_victim_brittle(no_entries, victim_fail),
            SuiteVictimComparison::Refuted
        );
        assert_eq!(
            compare_suite_victim_brittle(no_entries, victim_pass),
            SuiteVictimComparison::Confirmed
        );

        // 2. Direct `read_run_observation_from_dir` + `classify_triage_observations` where suite
        //    `events.jsonl` is corrupt/unreadable: must detect `!events_readable` and exclude
        //    the unattributed suite `TargetFailure` rather than blaming the victim.
        let store_direct = RunStore::new(dir.path().join("runs_direct_unreadable"));
        let suite_run_dir = store_direct.root().join("suite_unreadable");
        fs::create_dir_all(&suite_run_dir).unwrap();
        let suite_rec = dummy_record("suite_unreadable", "com.example.Suite", RunStatus::Fail, 5);
        store_direct
            .write_run_record(&suite_run_dir, &suite_rec)
            .unwrap();
        fs::write(suite_run_dir.join("events.jsonl"), "{not valid json\n").unwrap();
        let (loaded_suite, events_readable) =
            read_run_observation_from_dir(&store_direct, suite_rec, &suite_run_dir);
        assert!(!events_readable);
        assert!(loaded_suite.events.is_empty());

        let mut direct_obs = single_run_obs(
            dummy_record("iso_ok", target, RunStatus::Pass, 5),
            dir.path(),
        );
        direct_obs.suite_target = Some("com.example.Suite".to_string());
        direct_obs.runs_executed = 2;
        direct_obs.suite_run = Some(loaded_suite);
        let direct_rep = classify_triage_observations(&direct_obs);
        assert_ne!(direct_rep.category, TriageCategory::OrderDependency, "{direct_rep:?}");
        assert_ne!(direct_rep.category, TriageCategory::DeterministicFailure, "{direct_rep:?}");
        assert!(!direct_rep.order_dependent);
        assert_eq!(direct_rep.failing_run_id, None, "{direct_rep:?}");
        assert!(direct_rep.summary.contains("passed cleanly"), "{direct_rep:?}");

        // 3. End-to-end `run_triage` where suite `events.jsonl` is corrupt/unreadable:
        //    must NEVER report OrderDependency or DeterministicFailure.
        let store = RunStore::new(dir.path().join("runs_corrupt_suite"));
        let adapter = ScriptedTriageAdapter::new(
            r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
target=$(sed -n 's/.*"target": *"\([^"]*\)".*/\1/p' "$cfg")
if [ "$target" = "com.example.VictimTest#v" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"V.java:1","res":"","detail":""}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":null}
EOF
  exit 0
else
  # Corrupt/unreadable events.jsonl in suite run
  printf '{not valid json\n' > "$run_dir/events.jsonl"
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{"kind":"assertion","message":"suite failed","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi
"#,
        );
        let mut req = TriageRequest::new(base_test_req(target), dir.path().to_path_buf());
        req.suite_target = Some("com.example.Suite".to_string());
        let rep = run_triage(&store, &adapter, &req).unwrap();
        assert_ne!(rep.category, TriageCategory::OrderDependency, "{rep:?}");
        assert_ne!(rep.category, TriageCategory::DeterministicFailure, "{rep:?}");
        assert!(!rep.order_dependent);
        assert!(rep.diagnostics.iter().any(|d| d.contains("inconclusive")));
    }
}
