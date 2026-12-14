//! `rewind unleash` Phase 2/3: execute baselines and perturbation probes against enumerated
//! test classes, feed measured outcomes back into the Thompson bandit, attribute failures to
//! test methods, verify every lead (replay + passing counterfactual twin) and build gated
//! [`FlakeCandidate`]s.
//!
//! Execution is abstracted behind [`ProbeExecutor`] so the whole loop (budgeting, bandit
//! feedback, attribution, verification, verdict) is unit-testable with a scripted executor;
//! the real JVM executor lives in `rewind-cli`.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::bytecode::TestClassInfo;
use super::{
    evaluate_quarantine_gate, ArmStats, FlakeCandidate, ProbeArm, PruneReport, RunEvidence,
    TestRiskProfile, ThompsonBanditAllocator,
};
use crate::capsule_v2::FlakeAxis;
use crate::schema::{ClockEpoch, OutcomeBreakdown, OutcomeClass, PerturbationConfig, StrategyKind};

/// Arms `rewind unleash` schedules. `SurgicalSchedule` needs a crash trace (`slice-crash`)
/// and has no meaning for a repository whose tests pass, so it is never scheduled.
pub const UNLEASH_ARMS: [ProbeArm; 6] = [
    ProbeArm::NonDexShuffle,
    ProbeArm::TuscanOrder,
    ProbeArm::ClockDeadlineMargin,
    ProbeArm::PosSchedule,
    ProbeArm::SyncPRaceWitness,
    ProbeArm::StaleReadsWeakCas,
];

/// Canonical snake_case arm name.
pub fn arm_name(arm: ProbeArm) -> &'static str {
    match arm {
        ProbeArm::PosSchedule => "pos_schedule",
        ProbeArm::SurgicalSchedule => "surgical_schedule",
        ProbeArm::SyncPRaceWitness => "syncp_race_witness",
        ProbeArm::StaleReadsWeakCas => "stale_reads_weak_cas",
        ProbeArm::NonDexShuffle => "nondex_shuffle",
        ProbeArm::ClockDeadlineMargin => "clock_deadline_margin",
        ProbeArm::TuscanOrder => "tuscan_order",
    }
}

/// Parses an arm name (as printed by [`arm_name`]).
pub fn parse_arm(s: &str) -> Option<ProbeArm> {
    let t = s.trim().to_ascii_lowercase().replace('-', "_");
    ProbeArm::ALL.into_iter().find(|a| arm_name(*a) == t)
}

/// Flaky-test categories in the vocabulary used by the flaky-test literature (iDFlakies,
/// NonDex, iDoFT).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlakeCategory {
    ImplementationDependent,
    OrderDependentVictim,
    OrderDependentBrittle,
    NonIdempotent,
    TimeDependent,
    TimezoneDependent,
    LocaleDependent,
    /// Passes only because a sleep / timeout outlasts concurrent work.
    TimingMargin,
    Concurrency,
}

impl FlakeCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            FlakeCategory::ImplementationDependent => "implementation_dependent",
            FlakeCategory::OrderDependentVictim => "order_dependent_victim",
            FlakeCategory::OrderDependentBrittle => "order_dependent_brittle",
            FlakeCategory::NonIdempotent => "non_idempotent",
            FlakeCategory::TimeDependent => "time_dependent",
            FlakeCategory::TimezoneDependent => "timezone_dependent",
            FlakeCategory::LocaleDependent => "locale_dependent",
            FlakeCategory::TimingMargin => "timing_margin",
            FlakeCategory::Concurrency => "concurrency",
        }
    }

    /// One-sentence fix hint.
    pub fn fix_hint(self) -> &'static str {
        match self {
            FlakeCategory::ImplementationDependent => "assertion depends on HashMap/HashSet iteration or reflection order: compare order-insensitively, sort, or use LinkedHashMap/TreeMap",
            FlakeCategory::OrderDependentVictim => "fails after another test leaves shared (static) state behind: reset that state in @Before/@After or stop sharing it; the polluter is named in the witness",
            FlakeCategory::OrderDependentBrittle => "passes only when another test runs first and sets up state: make the test create the state it needs itself",
            FlakeCategory::NonIdempotent => "fails when run twice in one JVM: the test leaves state behind that breaks its own next run; clean it up in @After",
            FlakeCategory::TimeDependent => "depends on the current date/time: inject a java.time.Clock (or a fixed instant) instead of reading the system clock",
            FlakeCategory::TimezoneDependent => "depends on the JVM default time zone: pass an explicit ZoneId/TimeZone (e.g. ZoneOffset.UTC) to formatters and conversions",
            FlakeCategory::LocaleDependent => "depends on the JVM default locale: pass Locale.ROOT (or an explicit Locale) to String.format/toUpperCase/NumberFormat/DateTimeFormatter",
            FlakeCategory::TimingMargin => "passes only because a sleep/timeout outlasts concurrent work: wait on a real condition (join/latch/future/awaitility) instead of sleeping",
            FlakeCategory::Concurrency => "outcome depends on thread interleaving: protect the shared state (synchronized/Atomic*/concurrent collections) or wait on a real happens-before (join/latch/future) instead of timing",
        }
    }

    pub fn axis(self) -> FlakeAxis {
        match self {
            FlakeCategory::ImplementationDependent => FlakeAxis::CollectionHashOrder,
            FlakeCategory::OrderDependentVictim | FlakeCategory::NonIdempotent => {
                FlakeAxis::TestOrderPollution
            }
            FlakeCategory::OrderDependentBrittle => FlakeAxis::BrittleTest,
            FlakeCategory::TimeDependent
            | FlakeCategory::TimezoneDependent
            | FlakeCategory::LocaleDependent
            | FlakeCategory::TimingMargin => FlakeAxis::TimeOrDeadlineMargin,
            FlakeCategory::Concurrency => FlakeAxis::ThreadOrAsyncScheduleRace,
        }
    }

    fn severity(self) -> f64 {
        match self {
            FlakeCategory::Concurrency | FlakeCategory::TimingMargin => 9.0,
            FlakeCategory::OrderDependentVictim
            | FlakeCategory::OrderDependentBrittle
            | FlakeCategory::NonIdempotent => 8.0,
            FlakeCategory::ImplementationDependent => 7.0,
            FlakeCategory::TimeDependent
            | FlakeCategory::TimezoneDependent
            | FlakeCategory::LocaleDependent => 6.0,
        }
    }
}

/// One concrete execution request (a single JVM run).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeSpec {
    /// Execution-context key (module) whose classpath runs this request.
    pub module: String,
    /// `Class` / `Class#method` parts, run sequentially in one JVM.
    pub targets: Vec<String>,
    pub seed: u64,
    /// `None` = the default strategy (`pct`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<StrategyKind>,
    #[serde(default)]
    pub perturbations: PerturbationConfig,
    /// `None` = the executor's fixed default time zone (`UTC`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// `None` = the executor's fixed default locale (`ROOT`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    /// Human label of the perturbation (`baseline`, `collection_shuffle`, `timezone=...`).
    pub variant: String,
}

fn locale_parts(locale: &str) -> (String, String) {
    if locale.eq_ignore_ascii_case("ROOT") || locale == "C" {
        return (String::new(), String::new());
    }
    match locale.split_once('_').or_else(|| locale.split_once('-')) {
        Some((l, c)) => (l.to_string(), c.to_string()),
        None => (locale.to_string(), String::new()),
    }
}

impl ProbeSpec {
    pub fn target_string(&self) -> String {
        self.targets.join(" ")
    }

    fn with_targets(&self, targets: Vec<String>) -> Self {
        ProbeSpec {
            targets,
            ..self.clone()
        }
    }

    /// `rewind check` flags that reproduce this request (besides `--seed` / target).
    pub fn repro_flags(&self) -> Vec<String> {
        let mut f = Vec::new();
        if let Some(s) = self.strategy {
            f.push("--strategy".to_string());
            f.push(s.to_string());
        }
        let p = &self.perturbations;
        if p.collection_shuffle {
            f.push("--collection-shuffle".to_string());
        }
        if p.listdir_shuffle {
            f.push("--listdir-shuffle".to_string());
        }
        if let Some(s) = p.test_order_seed {
            f.push("--test-order-seed".to_string());
            f.push(s.to_string());
        }
        if let Some(e) = p.clock_epoch {
            f.push("--clock-epoch".to_string());
            f.push(e.as_str().to_string());
        }
        if p.clock_chaos {
            f.push("--clock-chaos".to_string());
        }
        if let Some(ns) = p.step_cost_ns {
            f.push("--step-cost-ns".to_string());
            f.push(ns.to_string());
        }
        if p.detect_races {
            f.push("--detect-races".to_string());
        }
        if p.detect_lock_cycles {
            f.push("--detect-lock-cycles".to_string());
        }
        if p.stale_reads {
            f.push("--stale-reads".to_string());
        }
        if p.spurious_wakeups {
            f.push("--spurious-wakeups".to_string());
        }
        // `rewind check` has no time zone / locale flag; the JVM system properties override
        // the launcher's fixed defaults.
        if let Some(tz) = &self.timezone {
            f.push(format!("--jvm-arg=-Duser.timezone={tz}"));
        }
        if let Some(loc) = &self.locale {
            let (l, c) = locale_parts(loc);
            f.push(format!("--jvm-arg=-Duser.language={l}"));
            f.push(format!("--jvm-arg=-Duser.country={c}"));
        }
        f
    }
}

/// Result of one test executed inside a run, in execution order.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestResult {
    pub test_id: String,
    pub failed: bool,
}

/// Measured outcome of one [`ProbeSpec`] execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeOutcome {
    pub run_id: String,
    pub outcome: OutcomeClass,
    pub event_hash: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<String>,
    /// First line of the failure message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_message: Option<String>,
    /// `file:line (function)` of the failure, when the runtime reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_location: Option<String>,
    /// `true` when `failure_location` points into a test framework / JDK frame.
    #[serde(default)]
    pub location_is_framework: bool,
    /// Per-test results observed in the run's event log (may be empty).
    #[serde(default)]
    pub test_results: Vec<TestResult>,
    pub cost_ms: f64,
}

fn is_timeout_failure_kind(kind: Option<&str>) -> bool {
    kind.is_some_and(|k| {
        k.eq_ignore_ascii_case("timeout") || k.eq_ignore_ascii_case("wall_timeout")
    })
}

fn is_wall_timeout_failure_kind(kind: Option<&str>) -> bool {
    kind.is_some_and(|k| k.eq_ignore_ascii_case("wall_timeout"))
}

impl ProbeOutcome {
    /// An execution that could not produce a run (counted as a harness error).
    pub fn harness_error(target: &str, message: &str) -> Self {
        ProbeOutcome {
            run_id: String::new(),
            outcome: OutcomeClass::HarnessError,
            event_hash: String::new(),
            target: target.to_string(),
            failure_kind: Some("harness_error".to_string()),
            failure_message: Some(first_line(message)),
            failure_location: None,
            location_is_framework: false,
            test_results: Vec::new(),
            cost_ms: 0.0,
        }
    }

    pub fn is_failure(&self) -> bool {
        self.outcome == OutcomeClass::TargetFailure
    }

    pub fn is_pass(&self) -> bool {
        self.outcome == OutcomeClass::TargetPass
    }

    /// A virtual-timeout failure of a probe that inflated per-step cost: the probe used up
    /// rewind's own virtual time budget (`--step-cost-ns` x steps > timeout), which says
    /// nothing about the test. Such a probe is invalid, never a lead.
    pub fn is_step_cost_budget_timeout(&self, spec: &ProbeSpec) -> bool {
        spec.perturbations.step_cost_ns.is_some()
            && self.is_failure()
            && is_timeout_failure_kind(self.failure_kind.as_deref())
    }

    pub fn failed_tests(&self) -> Vec<String> {
        let mut out = Vec::new();
        for r in &self.test_results {
            if r.failed && !out.contains(&r.test_id) {
                out.push(r.test_id.clone());
            }
        }
        out
    }

    fn evidence(&self, module: Option<String>) -> RunEvidence {
        let mut passed_tests = BTreeSet::new();
        let mut failed_tests = BTreeSet::new();
        for r in &self.test_results {
            if r.failed {
                failed_tests.insert(r.test_id.clone());
            } else {
                passed_tests.insert(r.test_id.clone());
            }
        }
        for failed in &failed_tests {
            passed_tests.remove(failed);
        }
        RunEvidence {
            outcome: self.outcome,
            event_hash: self.event_hash.clone(),
            target: self.target.clone(),
            module,
            inputs_hash: None,
            passed_tests,
            failed_tests,
        }
    }
}

pub fn first_line(s: &str) -> String {
    s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string()
}

/// Executes probe requests. Implementations must return one outcome per spec, in order.
pub trait ProbeExecutor {
    fn run_batch(&mut self, specs: &[ProbeSpec]) -> Vec<ProbeOutcome>;
    /// Milliseconds elapsed since the hunt started (wall clock for real executors).
    fn elapsed_ms(&self) -> u64;
    /// How many specs `run_batch` executes concurrently.
    fn parallelism(&self) -> usize {
        1
    }
}

/// Knobs for [`run_hunt`].
#[derive(Clone, Debug)]
pub struct HuntConfig {
    pub seed: u64,
    /// Maximum probe executions after baselines; `0` = every eligible unit once.
    pub budget: usize,
    /// Wall-clock cap in milliseconds; `0` = none.
    pub time_budget_ms: u64,
    pub seeds_per_probe: usize,
    pub arms: Vec<ProbeArm>,
    /// Host `(timezone, locale)` used to re-baseline classes that fail in the fixed default
    /// environment (`None` when the host matches the default).
    pub host_env: Option<(String, String)>,
    /// Maximum `(candidate, victim)` pair runs per order lead.
    pub max_pair_probes: usize,
    /// Maximum failing tests investigated per lead.
    pub max_tests_per_lead: usize,
}

impl Default for HuntConfig {
    fn default() -> Self {
        Self {
            seed: 0,
            budget: 0,
            time_budget_ms: 0,
            seeds_per_probe: 3,
            arms: UNLEASH_ARMS.to_vec(),
            host_env: None,
            max_pair_probes: 8,
            max_tests_per_lead: 5,
        }
    }
}

/// Per-arm execution accounting.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArmExecution {
    pub scheduled: usize,
    pub executed: usize,
    pub invalid: usize,
    pub hits: usize,
    pub cost_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineFailure {
    pub class_name: String,
    pub outcome: String,
    pub first_line: String,
    pub run_id: String,
    /// What was tried before giving up (host environment, other schedule seeds).
    pub triage: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnprobedEntry {
    pub target: String,
    pub arm: String,
    pub reason: String,
}

/// Disposition of the verification replay attempted for an unconfirmed probe failure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayDisposition {
    /// A valid completed replay ran and did not reproduce the probe failure.
    NotReproduced,
    /// The replay failed to complete validly (e.g. harness error, timeout, instrumentation abort).
    Invalid(String),
}

/// A probe failure that could not be verified into an admitted flake.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnconfirmedLead {
    pub test_id: String,
    pub arm: String,
    pub variant: String,
    pub reason: String,
    pub fail_run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_disposition: Option<ReplayDisposition>,
}

impl UnconfirmedLead {
    /// Returns `true` when this probe failure was never cleanly resolved (e.g. time budget
    /// expired before verification, attribution failed, investigation cap exceeded, replay
    /// ended invalidly, or gate check rejected it), vs. a valid completed replay showing the
    /// failure was not reproducible (`ReplayDisposition::NotReproduced`).
    pub fn is_unresolved_failure(&self) -> bool {
        !matches!(self.replay_disposition, Some(ReplayDisposition::NotReproduced))
    }
}

/// Counts failing probe leads in `unconfirmed` that remain unresolved.
pub fn count_unresolved_failures(unconfirmed: &[UnconfirmedLead]) -> usize {
    unconfirmed
        .iter()
        .filter(|u| u.is_unresolved_failure())
        .count()
}

/// Classes re-baselined in a non-default environment or schedule.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineNote {
    pub class_name: String,
    pub note: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HuntExecution {
    pub classes_discovered: usize,
    pub classes_baselined: usize,
    pub baseline_runs: usize,
    pub baseline_failures: Vec<BaselineFailure>,
    pub baseline_notes: Vec<BaselineNote>,
    pub probes: BTreeMap<String, ArmExecution>,
    pub probe_executions: usize,
    pub valid_probe_executions: usize,
    pub verification_runs: usize,
    pub unprobed: Vec<UnprobedEntry>,
    /// Classes statically pure (schedule arms skipped; other arms still run).
    pub pruned_pure: Vec<String>,
    /// `budget`, `time`, or `exhausted` (every eligible unit ran).
    pub stopped_by: String,
    pub wall_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HuntVerdict {
    FlakyTestsFound,
    NoFlakesFoundWithinBudget,
    Inconclusive,
    PlanOnly,
}

impl HuntVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            HuntVerdict::FlakyTestsFound => "flaky_tests_found",
            HuntVerdict::NoFlakesFoundWithinBudget => "no_flakes_found_within_budget",
            HuntVerdict::Inconclusive => "inconclusive",
            HuntVerdict::PlanOnly => "plan_only",
        }
    }

    /// `0` probes ran and nothing was admitted, `1` at least one flake admitted, `2`
    /// inconclusive (zero valid probes executed).
    pub fn exit_code(self) -> i32 {
        match self {
            HuntVerdict::FlakyTestsFound => 1,
            HuntVerdict::NoFlakesFoundWithinBudget | HuntVerdict::PlanOnly => 0,
            HuntVerdict::Inconclusive => 2,
        }
    }
}

/// Never a clean verdict without executed probes.
pub fn hunt_verdict(valid_probe_executions: usize, admitted: usize) -> (HuntVerdict, Option<String>) {
    hunt_verdict_with_unresolved(valid_probe_executions, admitted, 0)
}

/// Computes the hunt verdict, returning `Inconclusive` instead of a clean verdict when no
/// flakes were admitted and probe failures remain unresolved (such as time-budget expiry
/// before queued failing leads could be verified).
pub fn hunt_verdict_with_unresolved(
    valid_probe_executions: usize,
    admitted: usize,
    unresolved_failures: usize,
) -> (HuntVerdict, Option<String>) {
    if admitted > 0 {
        (HuntVerdict::FlakyTestsFound, None)
    } else if valid_probe_executions == 0 {
        (
            HuntVerdict::Inconclusive,
            Some("no valid perturbation probe was executed".to_string()),
        )
    } else if unresolved_failures > 0 {
        (
            HuntVerdict::Inconclusive,
            Some(format!(
                "{unresolved_failures} failing probe lead(s) remained unresolved before verification completed"
            )),
        )
    } else {
        (HuntVerdict::NoFlakesFoundWithinBudget, None)
    }
}

/// Output of [`run_hunt`].
#[derive(Clone, Debug, Default)]
pub struct HuntResult {
    pub execution: HuntExecution,
    /// Verified leads, to be gated (again) against the run store.
    pub candidates: Vec<FlakeCandidate>,
    pub unconfirmed: Vec<UnconfirmedLead>,
    pub prune_report: PruneReport,
    pub arm_stats: Vec<ArmStats>,
    /// Every executed run, by run id.
    pub evidence: BTreeMap<String, RunEvidence>,
    /// Executed test order of the failing run behind each order-dependent candidate.
    pub order_context: BTreeMap<String, Vec<String>>,
}

// ---------------------------------------------------------------------------
// Work units
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum UnitKind {
    NonDex,
    OrderWithin,
    OrderTwice,
    OrderIsolated,
    OrderCross,
    Clock(usize),
    Pos,
    SyncP,
    Stale,
}

#[derive(Clone, Debug)]
struct WorkUnit {
    arm: ProbeArm,
    kind: UnitKind,
    class_idx: Option<usize>,
    module: String,
    label: String,
    priority: f64,
    /// Specs of this unit already executed (a unit that stopped at a lead resumes here, so
    /// one hit does not hide other variants, e.g. a locale failure behind a time-zone one).
    skip: usize,
}

/// A planned unit, for `--plan-only` output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedUnit {
    pub arm: String,
    pub target: String,
    pub kind: String,
    pub runs: usize,
}

#[derive(Clone, Debug)]
struct ClassEnv {
    seed: u64,
    timezone: Option<String>,
    locale: Option<String>,
}

const TZ_VARIANTS: [&str; 4] = ["Pacific/Kiritimati", "America/Los_Angeles", "Asia/Kolkata", "UTC"];
const LOCALE_VARIANTS: [&str; 3] = ["tr_TR", "de_DE", "ROOT"];
const EPOCH_VARIANTS: [ClockEpoch; 4] = [
    ClockEpoch::Midnight,
    ClockEpoch::LeapDay,
    ClockEpoch::Y2038,
    ClockEpoch::Dst,
];

#[derive(Clone, Debug)]
enum ClockVariant {
    Epoch(ClockEpoch),
    Tz(&'static str),
    Locale(&'static str),
    Chaos,
    StepCost(u64, u64),
}

/// Virtual cost per scheduling step: makes concurrent work "take time" so a sleep used as
/// synchronization can return before the work finishes (sleeps otherwise return only at
/// quiescence under the virtual clock).
const STEP_COST_LADDER_NS: [u64; 3] = [1_000_000, 50_000_000, 1_000_000_000];

fn clock_variants(env: &ClassEnv, timing: bool) -> Vec<ClockVariant> {
    let tz = env.timezone.as_deref().unwrap_or("UTC");
    let loc = env.locale.as_deref().unwrap_or("ROOT");
    let mut v: Vec<ClockVariant> = EPOCH_VARIANTS.iter().map(|e| ClockVariant::Epoch(*e)).collect();
    v.extend(TZ_VARIANTS.iter().filter(|t| **t != tz).map(|t| ClockVariant::Tz(*t)));
    v.extend(
        LOCALE_VARIANTS
            .iter()
            .filter(|l| !l.eq_ignore_ascii_case(loc))
            .map(|l| ClockVariant::Locale(*l)),
    );
    v.push(ClockVariant::Chaos);
    if timing {
        for d in 0..3u64 {
            for ns in STEP_COST_LADDER_NS {
                v.push(ClockVariant::StepCost(ns, env.seed.wrapping_add(d)));
            }
        }
    }
    v
}

fn has_timing_risk(c: &TestClassInfo) -> bool {
    let r = &c.profile.risk;
    c.risk_unknown || ((r.threads > 0 || r.async_tasks > 0) && r.timers_clocks > 0)
}

fn has_schedule_risk(c: &TestClassInfo) -> bool {
    let r = &c.profile.risk;
    c.risk_unknown || r.threads > 0 || r.async_tasks > 0 || r.locks_atomics > 0
}

fn has_clock_risk(c: &TestClassInfo) -> bool {
    c.risk_unknown || c.profile.risk.timers_clocks > 0
}

fn has_order_surface(c: &TestClassInfo) -> bool {
    let r = &c.profile.risk;
    c.risk_unknown
        || r.static_writes > 0
        || r.static_reads > 0
        || r.file_writes > 0
        || r.file_reads > 0
}

fn build_units(
    classes: &[TestClassInfo],
    green: &[Option<ClassEnv>],
    cfg: &HuntConfig,
    unprobed: &mut Vec<UnprobedEntry>,
) -> Vec<WorkUnit> {
    let k = cfg.seeds_per_probe.max(1);
    let enabled: BTreeSet<ProbeArm> = cfg.arms.iter().copied().collect();
    let mut units = Vec::new();
    let mut not_eligible = |target: &str, arm: ProbeArm, why: &str| {
        if enabled.contains(&arm) {
            unprobed.push(UnprobedEntry {
                target: target.to_string(),
                arm: arm_name(arm).to_string(),
                reason: format!("not eligible: {why}"),
            });
        }
    };
    let mut modules: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, c) in classes.iter().enumerate() {
        let Some(env) = green[i].as_ref() else {
            continue;
        };
        let score = c.profile.risk.risk_score() + if c.risk_unknown { 100.0 } else { 0.0 };
        let r = &c.profile.risk;
        let mut push = |arm: ProbeArm, kind: UnitKind, bonus: f64| {
            if enabled.contains(&arm) {
                units.push(WorkUnit {
                    arm,
                    kind,
                    class_idx: Some(i),
                    module: c.module.clone(),
                    label: c.class_name.clone(),
                    priority: score + bonus,
                    skip: 0,
                });
            }
        };
        // NonDex and order probes run on every green class (static purity is not a soundness
        // proof); risky classes go first.
        push(ProbeArm::NonDexShuffle, UnitKind::NonDex, f64::from(r.rng_hash) * 10.0);
        let order_bonus = if has_order_surface(c) { 10.0 } else { 0.0 };
        if c.test_methods.len() >= 2 {
            push(ProbeArm::TuscanOrder, UnitKind::OrderWithin, order_bonus);
        }
        push(ProbeArm::TuscanOrder, UnitKind::OrderTwice, order_bonus);
        if c.test_methods.len() >= 2 && has_order_surface(c) {
            // Each test alone in a fresh JVM: exposes brittle tests whose setter always ran
            // first in the default (possibly @FixMethodOrder) order.
            push(ProbeArm::TuscanOrder, UnitKind::OrderIsolated, order_bonus - 1.0);
        }
        if has_clock_risk(c) {
            let n = clock_variants(env, has_timing_risk(c)).len();
            for chunk in 0..n.div_ceil(k) {
                // Earlier chunks first.
                push(
                    ProbeArm::ClockDeadlineMargin,
                    UnitKind::Clock(chunk),
                    f64::from(r.timers_clocks) * 10.0 - chunk as f64 * 1000.0,
                );
            }
        } else {
            not_eligible(&c.class_name, ProbeArm::ClockDeadlineMargin, "no clock/time zone/locale use in reachable bytecode");
        }
        if has_schedule_risk(c) {
            push(ProbeArm::PosSchedule, UnitKind::Pos, 0.0);
            push(ProbeArm::SyncPRaceWitness, UnitKind::SyncP, 0.0);
            push(ProbeArm::StaleReadsWeakCas, UnitKind::Stale, 0.0);
        } else {
            for arm in [ProbeArm::PosSchedule, ProbeArm::SyncPRaceWitness, ProbeArm::StaleReadsWeakCas] {
                not_eligible(&c.class_name, arm, "no threads/executors/locks in reachable bytecode");
            }
        }
        if env.seed == cfg.seed && env.timezone.is_none() && env.locale.is_none() {
            modules.entry(c.module.clone()).or_default().push(i);
        }
    }
    if enabled.contains(&ProbeArm::TuscanOrder) {
        for (module, idxs) in modules {
            if idxs.len() >= 2 {
                units.push(WorkUnit {
                    arm: ProbeArm::TuscanOrder,
                    kind: UnitKind::OrderCross,
                    class_idx: None,
                    module: module.clone(),
                    label: format!("module {module} ({} classes)", idxs.len()),
                    priority: 50.0,
                    skip: 0,
                });
            }
        }
    }
    units
}

fn base_spec(module: &str, targets: Vec<String>, env: &ClassEnv) -> ProbeSpec {
    ProbeSpec {
        module: module.to_string(),
        targets,
        seed: env.seed,
        strategy: None,
        perturbations: PerturbationConfig::default(),
        timezone: env.timezone.clone(),
        locale: env.locale.clone(),
        variant: "baseline".to_string(),
    }
}

fn unit_specs(
    unit: &WorkUnit,
    classes: &[TestClassInfo],
    green: &[Option<ClassEnv>],
    cfg: &HuntConfig,
) -> Vec<ProbeSpec> {
    let k = cfg.seeds_per_probe.max(1) as u64;
    if unit.kind == UnitKind::OrderCross {
        let env = ClassEnv {
            seed: cfg.seed,
            timezone: None,
            locale: None,
        };
        let members: Vec<String> = classes
            .iter()
            .enumerate()
            .filter(|(i, c)| {
                c.module == unit.module
                    && green[*i]
                        .as_ref()
                        .is_some_and(|e| e.seed == cfg.seed && e.timezone.is_none() && e.locale.is_none())
            })
            .map(|(_, c)| c.class_name.clone())
            .collect();
        if members.len() < 2 {
            return Vec::new();
        }
        let square = crate::tuscan::generate_tuscan_square(members.len());
        let mut seen: BTreeSet<Vec<String>> = BTreeSet::new();
        let mut orders: Vec<Vec<String>> = square
            .into_iter()
            .map(|row| row.into_iter().map(|idx| members[idx].clone()).collect())
            .filter(|order: &Vec<String>| seen.insert(order.clone()))
            .collect();
        let max_rows = cfg.seeds_per_probe.max(orders.len()).min(16);
        orders.truncate(max_rows);
        let total = orders.len();
        return orders
            .into_iter()
            .enumerate()
            .map(|(idx, targets)| {
                let mut spec = base_spec(&unit.module, targets, &env);
                spec.variant = format!("cross-class order: tuscan row {}/{}", idx + 1, total);
                spec
            })
            .collect();
    }
    let Some(ci) = unit.class_idx else {
        return Vec::new();
    };
    let c = &classes[ci];
    let Some(env) = green[ci].as_ref() else {
        return Vec::new();
    };
    let base = base_spec(&c.module, vec![c.class_name.clone()], env);
    let seeds = |start: u64| (0..k).map(move |i| start.wrapping_add(i));
    match &unit.kind {
        UnitKind::NonDex => seeds(env.seed)
            .map(|s| {
                let mut p = base.clone();
                p.seed = s;
                p.perturbations.collection_shuffle = true;
                p.perturbations.listdir_shuffle = true;
                p.variant = "collection_shuffle".to_string();
                p
            })
            .collect(),
        UnitKind::OrderWithin => (1..=k.max(4))
            .map(|i| {
                let mut p = base.clone();
                let s = cfg.seed.wrapping_add(i);
                p.perturbations.test_order_seed = Some(s);
                p.variant = format!("test_order_seed={s}");
                p
            })
            .collect(),
        UnitKind::OrderTwice => {
            let mut p = base.with_targets(vec![c.class_name.clone(), c.class_name.clone()]);
            p.variant = "class run twice in one JVM".to_string();
            vec![p]
        }
        UnitKind::Clock(chunk) => clock_variants(env, has_timing_risk(c))
            .into_iter()
            .skip(chunk * k as usize)
            .take(k as usize)
            .map(|v| {
                let mut p = base.clone();
                match v {
                    ClockVariant::Epoch(e) => {
                        p.perturbations.clock_epoch = Some(e);
                        p.variant = format!("clock_epoch={}", e.as_str());
                    }
                    ClockVariant::Tz(tz) => {
                        p.timezone = Some(tz.to_string());
                        p.locale = Some(env.locale.clone().unwrap_or_else(|| "ROOT".to_string()));
                        p.variant = format!("timezone={tz}");
                    }
                    ClockVariant::Locale(l) => {
                        p.locale = Some(l.to_string());
                        p.timezone = Some(env.timezone.clone().unwrap_or_else(|| "UTC".to_string()));
                        p.variant = format!("locale={l}");
                    }
                    ClockVariant::Chaos => {
                        p.perturbations.clock_chaos = true;
                        p.variant = "clock_chaos".to_string();
                    }
                    ClockVariant::StepCost(ns, seed) => {
                        p.seed = seed;
                        p.perturbations.step_cost_ns = Some(ns);
                        p.variant = format!("step_cost_ns={ns}");
                    }
                }
                p
            })
            .collect(),
        UnitKind::Pos => seeds(env.seed)
            .map(|s| {
                let mut p = base.clone();
                p.seed = s;
                p.strategy = Some(StrategyKind::Conflict);
                p.variant = "strategy=conflict (pos)".to_string();
                p
            })
            .collect(),
        UnitKind::SyncP => seeds(env.seed)
            .map(|s| {
                let mut p = base.clone();
                p.seed = s;
                p.perturbations.detect_races = true;
                p.perturbations.detect_lock_cycles = true;
                p.variant = "detect_races+detect_lock_cycles".to_string();
                p
            })
            .collect(),
        UnitKind::Stale => seeds(env.seed)
            .map(|s| {
                let mut p = base.clone();
                p.seed = s;
                p.perturbations.stale_reads = true;
                p.perturbations.spurious_wakeups = true;
                p.variant = "stale_reads+spurious_wakeups".to_string();
                p
            })
            .collect(),
        UnitKind::OrderIsolated => c
            .test_methods
            .iter()
            .take(20)
            .map(|m| {
                let mut p = base.with_targets(vec![format!("{}#{m}", c.class_name)]);
                p.variant = "test run alone in a fresh JVM".to_string();
                p
            })
            .collect(),
        UnitKind::OrderCross => Vec::new(),
    }
}

fn unit_kind_name(kind: &UnitKind) -> String {
    match kind {
        UnitKind::NonDex => "collection_shuffle seeds".to_string(),
        UnitKind::OrderWithin => "within-class test_order_seed".to_string(),
        UnitKind::OrderTwice => "class twice in one JVM".to_string(),
        UnitKind::OrderIsolated => "each test alone in a fresh JVM".to_string(),
        UnitKind::OrderCross => "cross-class order (tuscan square)".to_string(),
        UnitKind::Clock(c) => format!("clock/time zone/locale variants chunk {}", c + 1),
        UnitKind::Pos => "strategy conflict (pos) seeds".to_string(),
        UnitKind::SyncP => "detect_races+detect_lock_cycles seeds".to_string(),
        UnitKind::Stale => "stale_reads+spurious_wakeups seeds".to_string(),
    }
}

fn sort_units(units: &mut [WorkUnit]) {
    units.sort_by(|a, b| {
        b.priority
            .total_cmp(&a.priority)
            .then_with(|| a.label.cmp(&b.label))
    });
}

/// What `run_hunt` would execute if every class were baseline-green (for `--plan-only`).
pub fn plan_units(classes: &[TestClassInfo], cfg: &HuntConfig) -> (Vec<PlannedUnit>, Vec<UnprobedEntry>) {
    let green: Vec<Option<ClassEnv>> = classes
        .iter()
        .map(|_| {
            Some(ClassEnv {
                seed: cfg.seed,
                timezone: None,
                locale: None,
            })
        })
        .collect();
    let mut unprobed = Vec::new();
    let mut units = build_units(classes, &green, cfg, &mut unprobed);
    sort_units(&mut units);
    let planned = units
        .iter()
        .map(|u| PlannedUnit {
            arm: arm_name(u.arm).to_string(),
            target: u.label.clone(),
            kind: unit_kind_name(&u.kind),
            runs: unit_specs(u, classes, &green, cfg).len(),
        })
        .collect();
    (planned, unprobed)
}

// ---------------------------------------------------------------------------
// The hunt
// ---------------------------------------------------------------------------

struct Hunt<'a> {
    classes: &'a [TestClassInfo],
    cfg: &'a HuntConfig,
    exec: &'a mut dyn ProbeExecutor,
    start_ms: u64,
    green: Vec<Option<ClassEnv>>,
    baseline_out: Vec<Option<ProbeOutcome>>,
    evidence: BTreeMap<String, RunEvidence>,
    verification_runs: usize,
    candidates: Vec<FlakeCandidate>,
    unconfirmed: Vec<UnconfirmedLead>,
    confirmed_seen: BTreeSet<(String, String, FlakeCategory)>,
    attempted_leads: BTreeSet<(String, String, FlakeCategory, String, u64)>,
    order_context: BTreeMap<String, Vec<String>>,
}

fn class_of(test_id: &str) -> &str {
    test_id.split('#').next().unwrap_or(test_id)
}

impl Hunt<'_> {
    fn out_of_time(&self) -> bool {
        self.cfg.time_budget_ms > 0
            && self.exec.elapsed_ms().saturating_sub(self.start_ms) >= self.cfg.time_budget_ms
    }

    fn record(&mut self, specs: &[ProbeSpec], outs: &[ProbeOutcome]) {
        for (idx, o) in outs.iter().enumerate() {
            if !o.run_id.is_empty() {
                let module = specs.get(idx).map(|s| s.module.clone());
                self.evidence.insert(o.run_id.clone(), o.evidence(module));
            }
        }
    }

    /// Runs verification / attribution specs (not charged to the probe budget).
    fn verify(&mut self, specs: &[ProbeSpec]) -> Vec<ProbeOutcome> {
        let outs = self.exec.run_batch(specs);
        self.verification_runs += outs.len();
        self.record(specs, &outs);
        outs
    }

    fn verify_one(&mut self, spec: &ProbeSpec) -> ProbeOutcome {
        self.verify(std::slice::from_ref(spec))
            .into_iter()
            .next()
            .unwrap_or_else(|| ProbeOutcome::harness_error(&spec.target_string(), "executor returned no outcome"))
    }

    fn class_index(&self, module: &str, class_name: &str) -> Option<usize> {
        self.classes
            .iter()
            .position(|c| c.module == module && c.class_name == class_name)
    }

    fn env_of(&self, module: &str, class_name: &str) -> ClassEnv {
        self.class_index(module, class_name)
            .and_then(|i| self.green[i].clone())
            .unwrap_or(ClassEnv {
                seed: self.cfg.seed,
                timezone: None,
                locale: None,
            })
    }

    fn culprit(&self, module: &str, test_id: &str, out: &ProbeOutcome) -> String {
        if let Some(loc) = out.failure_location.as_ref() {
            if !out.location_is_framework {
                return loc.clone();
            }
        }
        let class = class_of(test_id);
        let method = test_id.split_once('#').map(|(_, m)| m).unwrap_or("");
        match self.class_index(module, class) {
            Some(i) if !method.is_empty() => self.classes[i].method_location(method),
            Some(i) => format!(
                "{} ({})",
                self.classes[i]
                    .source_file
                    .clone()
                    .unwrap_or_else(|| format!("{}.java", self.classes[i].simple_name())),
                class
            ),
            None => test_id.to_string(),
        }
    }

    fn is_confirmed(&self, module: &str, test_id: &str, category: FlakeCategory) -> bool {
        self.confirmed_seen
            .contains(&(module.to_string(), test_id.to_string(), category))
    }

    fn is_attempted(&self, spec: &ProbeSpec, test_id: &str, category: FlakeCategory) -> bool {
        self.attempted_leads.contains(&(
            spec.module.clone(),
            test_id.to_string(),
            category,
            spec.variant.clone(),
            spec.seed,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn mark_unconfirmed(
        &mut self,
        test_id: &str,
        arm: ProbeArm,
        spec: &ProbeSpec,
        fail: &ProbeOutcome,
        other: Option<&ProbeOutcome>,
        reason: String,
        category: FlakeCategory,
        replay_disposition: Option<ReplayDisposition>,
    ) {
        self.attempted_leads.insert((
            spec.module.clone(),
            test_id.to_string(),
            category,
            spec.variant.clone(),
            spec.seed,
        ));
        self.unconfirmed.push(UnconfirmedLead {
            test_id: test_id.to_string(),
            arm: arm_name(arm).to_string(),
            variant: format!("{} seed={}", spec.variant, spec.seed),
            reason,
            fail_run_id: fail.run_id.clone(),
            other_run_id: other.map(|o| o.run_id.clone()).filter(|s| !s.is_empty()),
            failure: fail.failure_message.clone(),
            replay_disposition,
        });
    }

    fn classify_unreproduced_replay(
        replay: &ProbeOutcome,
        fail_spec: &ProbeSpec,
        fail_out: &ProbeOutcome,
    ) -> (String, ReplayDisposition) {
        if !replay.outcome.is_valid_run() {
            let detail = match replay.failure_message.as_deref().filter(|m| !m.is_empty()) {
                Some(msg) => format!("{}: {msg}", replay.outcome),
                None => replay.outcome.to_string(),
            };
            let why = format!("replay invalid: the identical request ended with {detail} on replay");
            return (why, ReplayDisposition::Invalid(detail));
        }
        let is_timeout = replay.is_step_cost_budget_timeout(fail_spec)
            || is_timeout_failure_kind(replay.failure_kind.as_deref());
        if is_timeout {
            let kind = if replay.is_step_cost_budget_timeout(fail_spec) {
                "step_cost_budget_timeout"
            } else {
                replay.failure_kind.as_deref().unwrap_or("timeout")
            };
            let detail = match replay.failure_message.as_deref().filter(|m| !m.is_empty()) {
                Some(msg) => format!("{kind}: {msg}"),
                None => kind.to_string(),
            };
            let why = format!("replay invalid: the identical request timed out ({detail}) on replay");
            return (why, ReplayDisposition::Invalid(detail));
        }
        let why = if !replay.is_failure() {
            format!("not reproducible: the identical request {} on replay", replay.outcome)
        } else if replay.event_hash != fail_out.event_hash {
            "not reproducible: replay failed with a different event hash (nondeterminism outside rewind's control)".to_string()
        } else {
            "not reproducible: replay failed a different test".to_string()
        };
        (why, ReplayDisposition::NotReproduced)
    }

    /// Replays `fail_spec`, checks the pass twin, and records a candidate or an unconfirmed
    /// lead. Returns `true` when the candidate passed every gate.
    #[allow(clippy::too_many_arguments)]
    fn confirm(
        &mut self,
        test_id: &str,
        arm: ProbeArm,
        category: FlakeCategory,
        fail_spec: &ProbeSpec,
        fail_out: &ProbeOutcome,
        pass_spec: &ProbeSpec,
        pass_out: &ProbeOutcome,
        witness: String,
        polluter: Option<String>,
    ) -> bool {
        if self.out_of_time() {
            self.mark_unconfirmed(
                test_id,
                arm,
                fail_spec,
                fail_out,
                None,
                "time budget exhausted before verification".to_string(),
                category,
                None,
            );
            return false;
        }
        let targets_only_method =
            |spec: &ProbeSpec| !spec.targets.is_empty() && spec.targets.iter().all(|t| t == test_id);
        let method_failed = |o: &ProbeOutcome| o.failed_tests().iter().any(|t| t == test_id);
        let method_only_passed = |o: &ProbeOutcome| {
            o.test_results.iter().any(|r| r.test_id == test_id && !r.failed) && !method_failed(o)
        };
        if test_id.contains('#') {
            if method_only_passed(fail_out) {
                self.mark_unconfirmed(
                    test_id,
                    arm,
                    fail_spec,
                    fail_out,
                    None,
                    format!("failing run ({}) recorded {test_id} passing", fail_spec.variant),
                    category,
                    None,
                );
                return false;
            }
            if (!targets_only_method(fail_spec) || !fail_out.test_results.is_empty())
                && !method_failed(fail_out)
            {
                self.mark_unconfirmed(
                    test_id,
                    arm,
                    fail_spec,
                    fail_out,
                    None,
                    format!(
                        "failing run ({}) did not record {test_id} failing",
                        fail_spec.variant
                    ),
                    category,
                    None,
                );
                return false;
            }
        }
        let replay = self.verify_one(fail_spec);
        let timeout_mismatch = is_wall_timeout_failure_kind(replay.failure_kind.as_deref())
            || (is_timeout_failure_kind(replay.failure_kind.as_deref())
                && !is_timeout_failure_kind(fail_out.failure_kind.as_deref()));
        if test_id.contains('#')
            && !targets_only_method(fail_spec)
            && replay.is_failure()
            && !replay.is_step_cost_budget_timeout(fail_spec)
            && !timeout_mismatch
            && replay.event_hash == fail_out.event_hash
            && replay.test_results.is_empty()
        {
            self.mark_unconfirmed(
                test_id,
                arm,
                fail_spec,
                fail_out,
                Some(&replay),
                format!(
                    "class-level replay ({}) did not record per-method failure for {test_id}",
                    fail_spec.variant
                ),
                category,
                None,
            );
            return false;
        }
        let test_failed_again = |o: &ProbeOutcome| {
            o.is_failure()
                && !o.is_step_cost_budget_timeout(fail_spec)
                && !timeout_mismatch
                && (!test_id.contains('#')
                    || (!method_only_passed(o)
                        && ((targets_only_method(fail_spec) && o.test_results.is_empty())
                            || method_failed(o))))
        };
        if !test_failed_again(&replay) || replay.event_hash != fail_out.event_hash {
            let (why, disposition) =
                Self::classify_unreproduced_replay(&replay, fail_spec, fail_out);
            self.mark_unconfirmed(
                test_id,
                arm,
                fail_spec,
                fail_out,
                Some(&replay),
                why,
                category,
                Some(disposition),
            );
            return false;
        }
        if !pass_out.is_pass() {
            self.mark_unconfirmed(
                test_id,
                arm,
                fail_spec,
                fail_out,
                Some(pass_out),
                format!(
                    "no passing counterfactual: the unperturbed request ({}) was {}",
                    pass_spec.variant, pass_out.outcome
                ),
                category,
                None,
            );
            return false;
        }
        if test_id.contains('#') {
            let pass_targets_method = targets_only_method(pass_spec);
            let method_contradicted = method_failed(pass_out);
            let method_passed = method_only_passed(pass_out);
            if method_contradicted {
                self.mark_unconfirmed(
                    test_id,
                    arm,
                    fail_spec,
                    fail_out,
                    Some(pass_out),
                    format!(
                        "no passing counterfactual: run ({}) recorded {test_id} failing",
                        pass_spec.variant
                    ),
                    category,
                    None,
                );
                return false;
            }
            if !pass_targets_method && !method_passed {
                self.mark_unconfirmed(
                    test_id,
                    arm,
                    fail_spec,
                    fail_out,
                    Some(pass_out),
                    format!(
                        "no passing counterfactual: class-level run ({}) did not record {test_id} passing",
                        pass_spec.variant
                    ),
                    category,
                    None,
                );
                return false;
            }
            if !pass_out.test_results.is_empty() && !method_passed {
                self.mark_unconfirmed(
                    test_id,
                    arm,
                    fail_spec,
                    fail_out,
                    Some(pass_out),
                    format!(
                        "no passing counterfactual: run ({}) did not record {test_id} passing",
                        pass_spec.variant
                    ),
                    category,
                    None,
                );
                return false;
            }
        }
        if pass_out.event_hash == fail_out.event_hash {
            self.mark_unconfirmed(
                test_id,
                arm,
                fail_spec,
                fail_out,
                Some(pass_out),
                "pass and fail twins have identical event hashes".to_string(),
                category,
                None,
            );
            return false;
        }
        let culprit = self.culprit(&fail_spec.module, test_id, fail_out);
        let candidate = FlakeCandidate {
            test_id: test_id.to_string(),
            arm,
            axis: category.axis(),
            outcomes: OutcomeBreakdown {
                target_pass: 1,
                target_failure: 2,
                ..OutcomeBreakdown::default()
            },
            has_counterfactual_twin_proof: true,
            pass_twin_hash: Some(pass_out.event_hash.clone()),
            fail_twin_hash: Some(fail_out.event_hash.clone()),
            minimal_witness: Some(witness),
            reproducible_event_hash: Some(replay.event_hash.clone()),
            replay_verified: true,
            culprit_loc: Some(culprit),
            severity_score: category.severity(),
            pass_twin_run_id: Some(pass_out.run_id.clone()),
            fail_twin_run_id: Some(fail_out.run_id.clone()),
            replay_run_id: Some(replay.run_id.clone()),
            category: Some(category),
            variant: Some(fail_spec.variant.clone()),
            seed: Some(fail_spec.seed),
            failure: fail_out.failure_message.clone(),
            repro_targets: fail_spec.targets.clone(),
            repro_flags: fail_spec.repro_flags(),
            polluter,
            module: Some(fail_spec.module.clone()),
        };
        let decision = evaluate_quarantine_gate(&candidate, &self.evidence);
        if decision.admitted {
            self.confirmed_seen
                .insert((fail_spec.module.clone(), test_id.to_string(), category));
            self.candidates.push(candidate);
            true
        } else {
            let reason = decision
                .gates
                .iter()
                .filter(|g| !g.passed)
                .map(|g| format!("{}: {}", g.gate_name, g.detail))
                .collect::<Vec<_>>()
                .join("; ");
            self.mark_unconfirmed(
                test_id,
                arm,
                fail_spec,
                fail_out,
                Some(pass_out),
                reason,
                category,
                None,
            );
            false
        }
    }

    fn category_for(arm: ProbeArm, spec: &ProbeSpec) -> FlakeCategory {
        match arm {
            ProbeArm::NonDexShuffle => FlakeCategory::ImplementationDependent,
            ProbeArm::ClockDeadlineMargin => {
                if spec.variant.starts_with("step_cost_ns=") {
                    FlakeCategory::TimingMargin
                } else if spec.variant.starts_with("timezone=") {
                    FlakeCategory::TimezoneDependent
                } else if spec.variant.starts_with("locale=") {
                    FlakeCategory::LocaleDependent
                } else {
                    FlakeCategory::TimeDependent
                }
            }
            ProbeArm::TuscanOrder => FlakeCategory::OrderDependentVictim,
            _ => FlakeCategory::Concurrency,
        }
    }

    fn order_category_for(spec: &ProbeSpec, key: &str) -> FlakeCategory {
        if spec.targets.len() == 2 && spec.targets[0] == spec.targets[1] {
            FlakeCategory::NonIdempotent
        } else if spec.targets.len() == 1 && key.contains('#') && spec.targets[0] == key {
            FlakeCategory::OrderDependentBrittle
        } else {
            FlakeCategory::OrderDependentVictim
        }
    }

    fn drain_deadline_lead(&mut self, arm: ProbeArm, spec: &ProbeSpec, out: &ProbeOutcome) {
        let reason = "time budget exhausted before verification";
        let failing = out.failed_tests();
        if failing.is_empty() {
            let key = if arm == ProbeArm::TuscanOrder && spec.targets.len() > 1 {
                spec.target_string()
            } else {
                spec.targets.first().cloned().unwrap_or_default()
            };
            let cat = if arm == ProbeArm::TuscanOrder {
                Self::order_category_for(spec, &key)
            } else {
                Self::category_for(arm, spec)
            };
            if !self.is_confirmed(&spec.module, &key, cat)
                && !self.is_attempted(spec, &key, cat)
            {
                self.mark_unconfirmed(&key, arm, spec, out, None, reason.to_string(), cat, None);
            }
            return;
        }
        for t in failing {
            let cat = if arm == ProbeArm::TuscanOrder {
                Self::order_category_for(spec, &t)
            } else {
                Self::category_for(arm, spec)
            };
            let already_done = if arm == ProbeArm::TuscanOrder {
                [
                    FlakeCategory::OrderDependentVictim,
                    FlakeCategory::OrderDependentBrittle,
                    FlakeCategory::NonIdempotent,
                ]
                .iter()
                .any(|c| self.is_confirmed(&spec.module, &t, *c) || self.is_attempted(spec, &t, *c))
            } else {
                self.is_confirmed(&spec.module, &t, cat) || self.is_attempted(spec, &t, cat)
            };
            if !already_done {
                self.mark_unconfirmed(&t, arm, spec, out, None, reason.to_string(), cat, None);
            }
        }
    }

    /// The unperturbed request for `targets` in the victim class's baseline environment.
    fn unperturbed(&self, module: &str, targets: Vec<String>) -> ProbeSpec {
        let class = targets
            .last()
            .map(|t| class_of(t).to_string())
            .unwrap_or_default();
        base_spec(module, targets, &self.env_of(module, &class))
    }

    /// Constructs a counterfactual pass spec from a failing spec, preserving `module`, `targets`,
    /// `seed`, and non-perturbed env while removing only the tested perturbation.
    fn counterfactual_from_spec(&self, spec: &ProbeSpec, targets: Vec<String>) -> ProbeSpec {
        let class = targets
            .last()
            .map(|t| class_of(t).to_string())
            .unwrap_or_default();
        let env = self.env_of(&spec.module, &class);
        let (timezone, locale) = if spec.variant.starts_with("timezone=") {
            (env.timezone, spec.locale.clone())
        } else if spec.variant.starts_with("locale=") {
            (spec.timezone.clone(), env.locale)
        } else {
            (spec.timezone.clone(), spec.locale.clone())
        };
        ProbeSpec {
            module: spec.module.clone(),
            targets,
            seed: spec.seed,
            strategy: None,
            perturbations: PerturbationConfig::default(),
            timezone,
            locale,
            variant: "baseline".to_string(),
        }
    }

    /// Returns the cached passing baseline outcome ONLY if `pass_spec` matches the exact
    /// baseline spec that produced it (including seed, env, and targets).
    fn matching_baseline(&self, ci: Option<usize>, pass_spec: &ProbeSpec) -> Option<ProbeOutcome> {
        let i = ci?;
        let env = self.green[i].as_ref()?;
        let base = base_spec(
            &self.classes[i].module,
            vec![self.classes[i].class_name.clone()],
            env,
        );
        if *pass_spec != base {
            return None;
        }
        self.baseline_out[i].clone().filter(|b| b.is_pass())
    }

    /// Investigates a failing probe of a non-order arm. Returns `true` if anything was admitted.
    fn investigate_perturbation(
        &mut self,
        arm: ProbeArm,
        spec: &ProbeSpec,
        out: &ProbeOutcome,
        unit_seeds: &[u64],
    ) -> bool {
        let category = Self::category_for(arm, spec);
        let class = spec.targets.first().cloned().unwrap_or_default();
        let ci = self.class_index(&spec.module, class_of(&class));
        let mut failing = out.failed_tests();
        let mut method_outs: BTreeMap<String, (ProbeSpec, ProbeOutcome)> = BTreeMap::new();
        if failing.is_empty() {
            // The event log did not name the failing test: attribute by re-running each
            // test method with the same perturbation and seed.
            if self.cfg.max_tests_per_lead == 0 {
                let key = class.clone();
                if !self.is_confirmed(&spec.module, &key, category)
                    && !self.is_attempted(spec, &key, category)
                {
                    self.mark_unconfirmed(
                        &key,
                        arm,
                        spec,
                        out,
                        None,
                        "investigation cap exceeded".to_string(),
                        category,
                        None,
                    );
                }
                return false;
            }
            if let Some(i) = ci {
                let specs: Vec<ProbeSpec> = self.classes[i]
                    .test_methods
                    .iter()
                    .take(32)
                    .map(|m| spec.with_targets(vec![format!("{class}#{m}")]))
                    .collect();
                let outs = self.verify(&specs);
                for (s, o) in specs.into_iter().zip(outs) {
                    if o.is_failure() && !o.is_step_cost_budget_timeout(&s) {
                        let t = s.targets[0].clone();
                        failing.push(t.clone());
                        method_outs.insert(t, (s, o));
                    }
                }
            }
            if failing.is_empty() {
                let key = class.clone();
                if !self.is_confirmed(&spec.module, &key, category)
                    && !self.is_attempted(spec, &key, category)
                {
                    if self.out_of_time() {
                        self.mark_unconfirmed(
                            &key,
                            arm,
                            spec,
                            out,
                            None,
                            "time budget exhausted before verification".to_string(),
                            category,
                            None,
                        );
                        return false;
                    }
                    let pass_spec = self.counterfactual_from_spec(spec, spec.targets.clone());
                    let pass = self
                        .matching_baseline(ci, &pass_spec)
                        .unwrap_or_else(|| self.verify_one(&pass_spec));
                    let witness = format!("{} seed={} (failing test not identified)", spec.variant, spec.seed);
                    return self.confirm(&key, arm, category, spec, out, &pass_spec, &pass, witness, None);
                }
                return false;
            }
        }
        let mut admitted = false;
        let mut investigated = 0usize;
        for t in failing {
            if self.is_confirmed(&spec.module, &t, category)
                || self.is_attempted(spec, &t, category)
            {
                continue;
            }
            if investigated >= self.cfg.max_tests_per_lead {
                let (dead_spec, dead_out) = method_outs
                    .remove(&t)
                    .unwrap_or_else(|| (spec.clone(), out.clone()));
                self.mark_unconfirmed(
                    &t,
                    arm,
                    &dead_spec,
                    &dead_out,
                    None,
                    "investigation cap exceeded".to_string(),
                    category,
                    None,
                );
                continue;
            }
            if self.out_of_time() {
                let (dead_spec, dead_out) = method_outs
                    .remove(&t)
                    .unwrap_or_else(|| (spec.clone(), out.clone()));
                self.mark_unconfirmed(
                    &t,
                    arm,
                    &dead_spec,
                    &dead_out,
                    None,
                    "time budget exhausted before verification".to_string(),
                    category,
                    None,
                );
                continue;
            }
            investigated += 1;
            // Method-level attribution under the same perturbation (same seed first).
            let mut fail_pair = method_outs.remove(&t);
            if fail_pair.is_none() {
                let mut seeds = vec![spec.seed];
                seeds.extend(unit_seeds.iter().copied().filter(|s| *s != spec.seed));
                for s in seeds {
                    if self.out_of_time() {
                        break;
                    }
                    let mut ms = spec.with_targets(vec![t.clone()]);
                    ms.seed = s;
                    if self.is_attempted(&ms, &t, category) {
                        continue;
                    }
                    let mo = self.verify_one(&ms);
                    if mo.is_failure() && !mo.is_step_cost_budget_timeout(&ms) {
                        fail_pair = Some((ms, mo));
                        break;
                    }
                }
            }
            if fail_pair.is_none() && self.out_of_time() {
                self.mark_unconfirmed(
                    &t,
                    arm,
                    spec,
                    out,
                    None,
                    "time budget exhausted before verification".to_string(),
                    category,
                    None,
                );
                continue;
            }
            let (fail_spec, fail_out, pass_spec, pass_out) = match fail_pair {
                Some((ms, mo)) => {
                    if self.out_of_time() {
                        self.mark_unconfirmed(
                            &t,
                            arm,
                            &ms,
                            &mo,
                            None,
                            "time budget exhausted before verification".to_string(),
                            category,
                            None,
                        );
                        continue;
                    }
                    // Pass twin: the same single test without the perturbation, same seed.
                    let mut ps = self.counterfactual_from_spec(&ms, ms.targets.clone());
                    let mut po = self.verify_one(&ps);
                    if !po.is_pass() && category == FlakeCategory::Concurrency {
                        // The schedule is the perturbation: any passing schedule seed is a twin.
                        let env = self.env_of(&ms.module, class_of(&t));
                        for s in [env.seed, env.seed.wrapping_add(1), env.seed.wrapping_add(2)] {
                            if self.out_of_time() {
                                break;
                            }
                            if s == ms.seed {
                                continue;
                            }
                            let mut ps2 = ps.clone();
                            ps2.seed = s;
                            let po2 = self.verify_one(&ps2);
                            if po2.is_pass()
                                && (po2.test_results.is_empty()
                                    || po2
                                        .test_results
                                        .iter()
                                        .any(|r| r.test_id == t && !r.failed))
                            {
                                ps = ps2;
                                po = po2;
                                break;
                            }
                        }
                    }
                    (ms, mo, ps, po)
                }
                None => {
                    // Fails only in its class context: keep the class-level request and failing seed.
                    let ps = self.counterfactual_from_spec(spec, spec.targets.clone());
                    let po = self
                        .matching_baseline(ci, &ps)
                        .unwrap_or_else(|| self.verify_one(&ps));
                    (spec.clone(), out.clone(), ps, po)
                }
            };
            let witness = if category == FlakeCategory::Concurrency {
                format!(
                    "{} seed={} fails; unperturbed seed={} passes",
                    fail_spec.variant, fail_spec.seed, pass_spec.seed
                )
            } else {
                format!("{} seed={}", fail_spec.variant, fail_spec.seed)
            };
            admitted |= self.confirm(
                &t, arm, category, &fail_spec, &fail_out, &pass_spec, &pass_out, witness, None,
            );
        }
        admitted
    }

    /// Investigates a failing order probe: identify victim(s), classify victim / brittle /
    /// non-idempotent, and minimize to a `(polluter, victim)` pair when possible.
    fn investigate_order(&mut self, arm: ProbeArm, spec: &ProbeSpec, out: &ProbeOutcome) -> bool {
        let executed: Vec<&TestResult> = out.test_results.iter().collect();
        let failing = out.failed_tests();
        if failing.is_empty() {
            let key = spec.targets.first().cloned().unwrap_or_default();
            let cat = Self::order_category_for(spec, &key);
            if self.is_confirmed(&spec.module, &key, cat) || self.is_attempted(spec, &key, cat) {
                return false;
            }
            if self.out_of_time() {
                self.mark_unconfirmed(
                    &key,
                    arm,
                    spec,
                    out,
                    None,
                    "time budget exhausted before verification".to_string(),
                    cat,
                    None,
                );
                return false;
            }
            if spec.targets.iter().map(|t| class_of(t)).collect::<BTreeSet<_>>().len() == 1 {
                let ci = self.class_index(&spec.module, class_of(&key));
                if let Some(base) = ci.and_then(|i| self.baseline_out[i].clone()) {
                    let ps = self.unperturbed(&spec.module, vec![class_of(&key).to_string()]);
                    let witness = format!("{} (failing test not identified)", spec.variant);
                    return self.confirm(&key, arm, cat, spec, out, &ps, &base, witness, None);
                }
            }
            self.mark_unconfirmed(
                &key,
                arm,
                spec,
                out,
                None,
                "could not attribute the order failure to a test (no per-test results)".to_string(),
                cat,
                None,
            );
            return false;
        }
        let mut admitted = false;
        let mut investigated = 0usize;
        for v in failing {
            if [
                FlakeCategory::OrderDependentVictim,
                FlakeCategory::OrderDependentBrittle,
                FlakeCategory::NonIdempotent,
            ]
            .iter()
            .any(|c| self.is_confirmed(&spec.module, &v, *c) || self.is_attempted(spec, &v, *c))
            {
                continue;
            }
            if investigated >= self.cfg.max_tests_per_lead {
                self.mark_unconfirmed(
                    &v,
                    arm,
                    spec,
                    out,
                    None,
                    "investigation cap exceeded".to_string(),
                    Self::order_category_for(spec, &v),
                    None,
                );
                continue;
            }
            if self.out_of_time() {
                self.mark_unconfirmed(
                    &v,
                    arm,
                    spec,
                    out,
                    None,
                    "time budget exhausted before verification".to_string(),
                    Self::order_category_for(spec, &v),
                    None,
                );
                continue;
            }
            investigated += 1;
            let order: Vec<String> = executed.iter().map(|r| r.test_id.clone()).collect();
            let alone_spec = self.unperturbed(&spec.module, vec![v.clone()]);
            let alone = self.verify_one(&alone_spec);
            if !alone.is_pass() && !alone.is_failure() {
                self.mark_unconfirmed(
                    &v,
                    arm,
                    spec,
                    out,
                    Some(&alone),
                    format!("running the test alone was {}", alone.outcome),
                    FlakeCategory::OrderDependentVictim,
                    None,
                );
                continue;
            }
            if alone.is_failure() {
                // Brittle: fails on its own; passes only after some state-setter ran.
                let cls = class_of(&v).to_string();
                let before: Vec<String> = self
                    .class_index(&spec.module, &cls)
                    .and_then(|i| self.baseline_out[i].as_ref())
                    .map(|b| {
                        let pos = b.test_results.iter().position(|r| r.test_id == v);
                        b.test_results
                            .iter()
                            .take(pos.unwrap_or(0))
                            .map(|r| r.test_id.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let mut pass_pair: Option<(ProbeSpec, ProbeOutcome, String)> = None;
                for s in before.iter().rev().take(self.cfg.max_pair_probes) {
                    if self.out_of_time() {
                        break;
                    }
                    let ps = self.unperturbed(&spec.module, vec![s.clone(), v.clone()]);
                    let po = self.verify_one(&ps);
                    if po.is_pass()
                        && (po.test_results.is_empty()
                            || po
                                .test_results
                                .iter()
                                .any(|r| r.test_id == v && !r.failed))
                    {
                        pass_pair = Some((ps, po, s.clone()));
                        break;
                    }
                }
                if pass_pair.is_none() && self.out_of_time() {
                    self.mark_unconfirmed(
                        &v,
                        arm,
                        &alone_spec,
                        &alone,
                        None,
                        "time budget exhausted before verification".to_string(),
                        FlakeCategory::OrderDependentBrittle,
                        None,
                    );
                    continue;
                }
                let (ps, po, setter) = match pass_pair {
                    Some((ps, po, s)) => (ps, po, Some(s)),
                    None => {
                        let ps = self.unperturbed(&spec.module, vec![cls.clone()]);
                        let po = self
                            .class_index(&spec.module, &cls)
                            .and_then(|i| self.baseline_out[i].clone())
                            .unwrap_or_else(|| self.verify_one(&ps));
                        (ps, po, None)
                    }
                };
                let witness = match &setter {
                    Some(s) => format!("fails alone; passes after {s}"),
                    None => format!("fails alone; passes in its class's default order ({})", spec.variant),
                };
                self.order_context.insert(v.clone(), order.clone());
                admitted |= self.confirm(
                    &v,
                    arm,
                    FlakeCategory::OrderDependentBrittle,
                    &alone_spec,
                    &alone,
                    &ps,
                    &po,
                    witness,
                    setter,
                );
                continue;
            }
            // Victim: passes alone. Find a single polluter among tests that ran before it.
            let fail_pos = executed
                .iter()
                .rposition(|r| r.test_id == v && r.failed)
                .unwrap_or(executed.len());
            let mut preds: Vec<String> = Vec::new();
            for r in executed[..fail_pos].iter().rev() {
                if !preds.contains(&r.test_id) {
                    preds.push(r.test_id.clone());
                }
            }
            // Re-running the victim itself first detects non-idempotence.
            if let Some(p) = preds.iter().position(|p| *p == v) {
                let me = preds.remove(p);
                preds.insert(0, me);
            }
            let mut found: Option<(ProbeSpec, ProbeOutcome, String)> = None;
            for p in preds.into_iter().take(self.cfg.max_pair_probes) {
                if self.out_of_time() {
                    break;
                }
                let ps = self.unperturbed(&spec.module, vec![p.clone(), v.clone()]);
                let po = self.verify_one(&ps);
                if po.is_failure() && po.failed_tests().iter().any(|t| *t == v) {
                    found = Some((ps, po, p));
                    break;
                }
            }
            self.order_context.insert(v.clone(), order.clone());
            match found {
                Some((fs, fo, p)) => {
                    let cat = if p == v {
                        FlakeCategory::NonIdempotent
                    } else {
                        FlakeCategory::OrderDependentVictim
                    };
                    let witness = if p == v {
                        format!("{v} fails on its second run in one JVM")
                    } else {
                        format!("{p} then {v}: {v} fails; {v} alone passes")
                    };
                    let polluter = if p == v { None } else { Some(p) };
                    admitted |= self.confirm(&v, arm, cat, &fs, &fo, &alone_spec, &alone, witness, polluter);
                }
                None => {
                    let cat = if spec.targets.len() == 2 && spec.targets[0] == spec.targets[1] {
                        FlakeCategory::NonIdempotent
                    } else {
                        FlakeCategory::OrderDependentVictim
                    };
                    // Pass twin: the same target set in its default order.
                    let ps = if spec.targets.len() == 1 || cat == FlakeCategory::NonIdempotent {
                        self.unperturbed(&spec.module, vec![class_of(&v).to_string()])
                    } else {
                        alone_spec.clone()
                    };
                    let po = if ps.targets == alone_spec.targets {
                        alone.clone()
                    } else if let Some(base) = self
                        .class_index(&spec.module, class_of(&v))
                        .and_then(|i| self.baseline_out[i].clone())
                    {
                        base
                    } else if self.out_of_time() {
                        self.mark_unconfirmed(
                            &v,
                            arm,
                            spec,
                            out,
                            None,
                            "time budget exhausted before verification".to_string(),
                            cat,
                            None,
                        );
                        continue;
                    } else {
                        self.verify_one(&ps)
                    };
                    let witness = format!("{}: {v} fails (no single polluter found)", spec.variant);
                    admitted |= self.confirm(&v, arm, cat, spec, out, &ps, &po, witness, None);
                }
            }
        }
        admitted
    }
}

/// Runs baselines, then bandit-driven perturbation probes until the budget, the time budget,
/// or the eligible work is exhausted; verifies every lead.
pub fn run_hunt(
    classes: &[TestClassInfo],
    cfg: &HuntConfig,
    exec: &mut dyn ProbeExecutor,
) -> HuntResult {
    let start_ms = exec.elapsed_ms();
    let mut hunt = Hunt {
        classes,
        cfg,
        exec,
        start_ms,
        green: vec![None; classes.len()],
        baseline_out: vec![None; classes.len()],
        evidence: BTreeMap::new(),
        verification_runs: 0,
        candidates: Vec::new(),
        unconfirmed: Vec::new(),
        confirmed_seen: BTreeSet::new(),
        attempted_leads: BTreeSet::new(),
        order_context: BTreeMap::new(),
    };
    let mut execution = HuntExecution {
        classes_discovered: classes.len(),
        ..HuntExecution::default()
    };

    // ---- Baselines --------------------------------------------------------------------
    let default_env = ClassEnv {
        seed: cfg.seed,
        timezone: None,
        locale: None,
    };
    let specs: Vec<ProbeSpec> = classes
        .iter()
        .map(|c| base_spec(&c.module, vec![c.class_name.clone()], &default_env))
        .collect();
    let outs = hunt.exec.run_batch(&specs);
    execution.baseline_runs += outs.len();
    hunt.record(&specs, &outs);
    let mut failing: Vec<(usize, ProbeOutcome, Vec<String>)> = Vec::new();
    for (i, o) in outs.into_iter().enumerate() {
        if o.is_pass() {
            hunt.green[i] = Some(default_env.clone());
            hunt.baseline_out[i] = Some(o);
        } else {
            failing.push((i, o, Vec::new()));
        }
    }
    // Triage 1: the host's time zone / locale (tests written for the author's machine).
    if let Some((tz, loc)) = cfg.host_env.clone() {
        let idxs: Vec<usize> = failing
            .iter()
            .filter(|(_, o, _)| o.is_failure())
            .map(|(i, _, _)| *i)
            .collect();
        if !idxs.is_empty() {
            let env = ClassEnv {
                seed: cfg.seed,
                timezone: Some(tz.clone()),
                locale: Some(loc.clone()),
            };
            let specs: Vec<ProbeSpec> = idxs
                .iter()
                .map(|i| base_spec(&classes[*i].module, vec![classes[*i].class_name.clone()], &env))
                .collect();
            let outs = hunt.exec.run_batch(&specs);
            execution.baseline_runs += outs.len();
            hunt.record(&specs, &outs);
            for (i, o) in idxs.into_iter().zip(outs) {
                if o.is_pass() {
                    hunt.green[i] = Some(env.clone());
                    hunt.baseline_out[i] = Some(o);
                    execution.baseline_notes.push(BaselineNote {
                        class_name: classes[i].class_name.clone(),
                        note: format!(
                            "fails in the fixed default environment (UTC, ROOT locale) but passes with the host's timezone={tz} locale={loc}; probed in the host environment"
                        ),
                    });
                } else if let Some(f) = failing.iter_mut().find(|(j, _, _)| *j == i) {
                    f.2.push(format!("host timezone={tz} locale={loc}: {}", o.outcome));
                }
            }
        }
    }
    // Triage 2: other schedule seeds for classes that use threads (a seed-dependent
    // baseline failure is itself a schedule flake; the schedule arms rediscover it).
    let k = cfg.seeds_per_probe.max(1) as u64;
    for (i, o, notes) in failing.iter_mut() {
        if hunt.green[*i].is_some() || !o.is_failure() || !has_schedule_risk(&classes[*i]) {
            continue;
        }
        let specs: Vec<ProbeSpec> = (1..k.max(2))
            .map(|d| {
                let env = ClassEnv {
                    seed: cfg.seed.wrapping_add(d),
                    timezone: None,
                    locale: None,
                };
                base_spec(&classes[*i].module, vec![classes[*i].class_name.clone()], &env)
            })
            .collect();
        let outs = hunt.exec.run_batch(&specs);
        execution.baseline_runs += outs.len();
        hunt.record(&specs, &outs);
        if let Some((s, po)) = specs.iter().zip(outs).find(|(_, po)| po.is_pass()) {
            hunt.green[*i] = Some(ClassEnv {
                seed: s.seed,
                timezone: None,
                locale: None,
            });
            hunt.baseline_out[*i] = Some(po);
            execution.baseline_notes.push(BaselineNote {
                class_name: classes[*i].class_name.clone(),
                note: format!(
                    "fails at schedule seed {} but passes at seed {}: schedule-dependent; probed from seed {}",
                    cfg.seed, s.seed, s.seed
                ),
            });
        } else {
            notes.push(format!(
                "schedule seeds {}..{}: all fail",
                cfg.seed,
                cfg.seed.wrapping_add(k.max(2) - 1)
            ));
        }
    }
    for (i, o, notes) in failing {
        if hunt.green[i].is_some() {
            continue;
        }
        execution.baseline_failures.push(BaselineFailure {
            class_name: classes[i].class_name.clone(),
            outcome: o.outcome.as_str().to_string(),
            first_line: o
                .failure_message
                .clone()
                .unwrap_or_else(|| o.failure_kind.clone().unwrap_or_default()),
            run_id: o.run_id.clone(),
            triage: if notes.is_empty() {
                "none applicable".to_string()
            } else {
                notes.join("; ")
            },
        });
    }
    execution.classes_baselined = hunt.green.iter().filter(|g| g.is_some()).count();

    // ---- Profiles & pruning -----------------------------------------------------------
    let profiles: Vec<TestRiskProfile> = classes
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut p = c.profile.clone();
            if let Some(o) = &hunt.baseline_out[i] {
                p.avg_cost_ms = o.cost_ms;
            }
            p
        })
        .collect();
    let unknown_tests: BTreeSet<String> = classes
        .iter()
        .filter(|c| c.risk_unknown)
        .map(|c| c.class_name.clone())
        .collect();
    let prune_report = super::prune_pure_tests_excluding_unknown(&profiles, &unknown_tests);
    execution.pruned_pure = prune_report.pruned_pure_tests.clone();

    // ---- Probe loop -------------------------------------------------------------------
    let mut unprobed = Vec::new();
    let mut units = build_units(classes, &hunt.green, cfg, &mut unprobed);
    for (i, c) in classes.iter().enumerate() {
        if hunt.green[i].is_none() {
            for arm in &cfg.arms {
                unprobed.push(UnprobedEntry {
                    target: c.class_name.clone(),
                    arm: arm_name(*arm).to_string(),
                    reason: "baseline failed".to_string(),
                });
            }
        }
    }
    sort_units(&mut units);
    let mut queues: BTreeMap<ProbeArm, Vec<WorkUnit>> = BTreeMap::new();
    for u in units {
        execution
            .probes
            .entry(arm_name(u.arm).to_string())
            .or_default()
            .scheduled += unit_specs(&u, classes, &hunt.green, cfg).len();
        queues.entry(u.arm).or_default().push(u);
    }
    for q in queues.values_mut() {
        q.reverse(); // pop() takes the highest priority
    }
    let mean_cost = {
        let costs: Vec<f64> = hunt
            .baseline_out
            .iter()
            .flatten()
            .map(|o| o.cost_ms)
            .filter(|c| c.is_finite() && *c > 0.0)
            .collect();
        if costs.is_empty() {
            100.0
        } else {
            costs.iter().sum::<f64>() / costs.len() as f64
        }
    };
    let init: BTreeMap<ProbeArm, f64> = ProbeArm::ALL.iter().map(|a| (*a, mean_cost)).collect();
    let mut bandit = ThompsonBanditAllocator::with_initial_costs(cfg.seed, &init);
    let parallel = hunt.exec.parallelism().max(1);
    let mut stopped_by = "exhausted".to_string();
    loop {
        if hunt.out_of_time() {
            stopped_by = "time".to_string();
            break;
        }
        if cfg.budget > 0 && execution.probe_executions >= cfg.budget {
            stopped_by = "budget".to_string();
            break;
        }
        let eligible: Vec<ProbeArm> = queues
            .iter()
            .filter(|(_, q)| !q.is_empty())
            .map(|(a, _)| *a)
            .collect();
        let Some(arm) = bandit.select_arm(&eligible) else {
            break;
        };
        let Some(unit) = queues.get_mut(&arm).and_then(Vec::pop) else {
            break;
        };
        let mut specs: Vec<ProbeSpec> = unit_specs(&unit, classes, &hunt.green, cfg)
            .into_iter()
            .skip(unit.skip)
            .collect();
        let remaining_specs = specs.len();
        if cfg.budget > 0 {
            specs.truncate(cfg.budget - execution.probe_executions);
        }
        let unit_seeds: Vec<u64> = specs.iter().map(|s| s.seed).collect();
        let mut leads: VecDeque<(ProbeSpec, ProbeOutcome)> = VecDeque::new();
        let mut cost = 0.0;
        let mut ran = 0usize;
        let mut sequences: Vec<Vec<String>> = Vec::new();
        for chunk in specs.chunks(parallel) {
            let outs = hunt.exec.run_batch(chunk);
            hunt.record(chunk, &outs);
            let stats = execution.probes.entry(arm_name(arm).to_string()).or_default();
            for (s, o) in chunk.iter().zip(outs) {
                ran += 1;
                stats.executed += 1;
                stats.cost_ms += o.cost_ms;
                cost += o.cost_ms;
                let budget_timeout = o.is_step_cost_budget_timeout(s);
                if (o.is_pass() || o.is_failure()) && !budget_timeout {
                    execution.valid_probe_executions += 1;
                } else {
                    stats.invalid += 1;
                }
                if o.is_pass() {
                    sequences.push(o.test_results.iter().map(|r| r.test_id.clone()).collect());
                }
                if o.is_failure() && !budget_timeout {
                    leads.push_back((s.clone(), o));
                }
            }
            if !leads.is_empty() || hunt.out_of_time() {
                break;
            }
        }
        execution.probe_executions += ran;
        // A unit that stopped at a lead resumes with its remaining specs (next in its arm's
        // queue): other variants can expose other tests or categories. Order units are not
        // resumed: their lead is followed up by the pair search in `investigate_order`.
        if !leads.is_empty() && arm != ProbeArm::TuscanOrder && ran < remaining_specs {
            let mut rest = unit.clone();
            rest.skip += ran;
            queues.entry(arm).or_default().push(rest);
        }
        if unit.kind == UnitKind::OrderWithin
            && leads.is_empty()
            && sequences.len() >= 2
            && !sequences[0].is_empty()
            && sequences.iter().all(|q| *q == sequences[0])
        {
            unprobed.push(UnprobedEntry {
                target: unit.label.clone(),
                arm: arm_name(arm).to_string(),
                reason: "order not varied: every test_order_seed ran the tests in the same order (@FixMethodOrder or a custom runner); only the twice-in-one-JVM and cross-class probes reordered it".to_string(),
            });
        }
        let mut found = false;
        while let Some((s, o)) = leads.pop_front() {
            if hunt.out_of_time() {
                hunt.drain_deadline_lead(arm, &s, &o);
                continue;
            }
            let hit = if arm == ProbeArm::TuscanOrder {
                hunt.investigate_order(arm, &s, &o)
            } else {
                hunt.investigate_perturbation(arm, &s, &o, &unit_seeds)
            };
            if hit {
                found = true;
                execution
                    .probes
                    .entry(arm_name(arm).to_string())
                    .or_default()
                    .hits += 1;
            }
        }
        bandit.record_outcome(arm, found, if ran > 0 { cost / ran as f64 } else { cost });
    }
    for (arm, q) in queues {
        for u in q {
            unprobed.push(UnprobedEntry {
                target: u.label.clone(),
                arm: arm_name(arm).to_string(),
                reason: stopped_by.clone(),
            });
        }
    }
    execution.unprobed = unprobed;
    execution.stopped_by = stopped_by;
    execution.verification_runs = hunt.verification_runs;
    execution.wall_ms = hunt.exec.elapsed_ms().saturating_sub(start_ms);

    HuntResult {
        execution,
        candidates: hunt.candidates,
        unconfirmed: hunt.unconfirmed,
        prune_report,
        arm_stats: bandit.arm_stats().values().cloned().collect(),
        evidence: hunt.evidence,
        order_context: hunt.order_context,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{build_verified_proof_report, RiskVector};
    use super::*;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    enum FakeResult {
        Pass,
        Fail(Vec<String>),
        Invalid,
        /// rewind's virtual timeout (run status `timeout`, no test assertion failed).
        VirtualTimeout,
    }

    type Rule = Box<dyn FnMut(&ProbeSpec, &[String], usize) -> FakeResult>;

    /// Scripted executor: expands targets into test ids, asks `rule` for the result, and
    /// produces deterministic hashes (identical requests replay to identical hashes).
    struct Fake {
        clock: u64,
        cost: u64,
        parallelism: usize,
        n: usize,
        methods: BTreeMap<(String, String), Vec<String>>,
        rule: Rule,
        seen: BTreeMap<String, usize>,
        log: Vec<ProbeSpec>,
    }

    impl Fake {
        fn new(classes: &[TestClassInfo], rule: Rule) -> Self {
            Fake {
                clock: 0,
                cost: 100,
                parallelism: 1,
                n: 0,
                methods: classes
                    .iter()
                    .map(|c| ((c.module.clone(), c.class_name.clone()), c.test_methods.clone()))
                    .collect(),
                rule,
                seen: BTreeMap::new(),
                log: Vec::new(),
            }
        }

        fn with_parallelism(mut self, parallelism: usize) -> Self {
            self.parallelism = parallelism.max(1);
            self
        }

        fn expand(&self, spec: &ProbeSpec) -> Vec<String> {
            let mut order = Vec::new();
            for part in &spec.targets {
                if part.contains('#') {
                    order.push(part.clone());
                    continue;
                }
                let mut ms: Vec<String> = self
                    .methods
                    .get(&(spec.module.clone(), part.clone()))
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|m| format!("{part}#{m}"))
                    .collect();
                if let Some(s) = spec.perturbations.test_order_seed {
                    let len = ms.len().max(1);
                    ms.rotate_left((s as usize) % len);
                }
                order.extend(ms);
            }
            order
        }
    }

    impl ProbeExecutor for Fake {
        fn run_batch(&mut self, specs: &[ProbeSpec]) -> Vec<ProbeOutcome> {
            specs
                .iter()
                .map(|spec| {
                    self.log.push(spec.clone());
                    self.clock += self.cost;
                    self.n += 1;
                    let key = serde_json::to_string(spec).unwrap();
                    let nth = *self.seen.entry(key.clone()).and_modify(|c| *c += 1).or_insert(0);
                    let order = self.expand(spec);
                    let res = (self.rule)(spec, &order, nth);
                    let timed_out = matches!(res, FakeResult::VirtualTimeout);
                    let (outcome, failed): (OutcomeClass, Vec<String>) = match res {
                        FakeResult::Pass => (OutcomeClass::TargetPass, Vec::new()),
                        FakeResult::Fail(f) => (OutcomeClass::TargetFailure, f),
                        FakeResult::Invalid => (OutcomeClass::HarnessError, Vec::new()),
                        FakeResult::VirtualTimeout => (OutcomeClass::TargetFailure, Vec::new()),
                    };
                    let mut h = DefaultHasher::new();
                    key.hash(&mut h);
                    outcome.as_str().hash(&mut h);
                    failed.hash(&mut h);
                    let test_results = if outcome == OutcomeClass::HarnessError {
                        Vec::new()
                    } else {
                        order
                            .iter()
                            .map(|t| TestResult {
                                test_id: t.clone(),
                                failed: failed.contains(t),
                            })
                            .collect()
                    };
                    ProbeOutcome {
                        run_id: format!("run{:04}", self.n),
                        outcome,
                        event_hash: format!("sha256:{:016x}", h.finish()),
                        target: spec.target_string(),
                        failure_kind: (outcome == OutcomeClass::TargetFailure).then(|| {
                            if timed_out { "timeout" } else { "assertion" }.to_string()
                        }),
                        failure_message: failed.first().map(|t| format!("AssertionError in {t}")),
                        failure_location: Some("Assert.java:117 (org.junit.Assert.assertEquals)".to_string()),
                        location_is_framework: true,
                        test_results,
                        cost_ms: self.cost as f64,
                    }
                })
                .collect()
        }

        fn elapsed_ms(&self) -> u64 {
            self.clock
        }

        fn parallelism(&self) -> usize {
            self.parallelism
        }
    }

    fn class(name: &str, methods: &[&str], risk: RiskVector) -> TestClassInfo {
        TestClassInfo {
            class_name: name.to_string(),
            module: "m".to_string(),
            framework: "junit4".to_string(),
            test_methods: methods.iter().map(|m| m.to_string()).collect(),
            profile: TestRiskProfile {
                test_id: name.to_string(),
                risk,
                ..TestRiskProfile::default()
            },
            ..TestClassInfo::default()
        }
    }

    fn rng_risk() -> RiskVector {
        RiskVector {
            rng_hash: 1,
            ..RiskVector::default()
        }
    }

    fn cfg_with(arms: &[ProbeArm]) -> HuntConfig {
        HuntConfig {
            seed: 7,
            arms: arms.to_vec(),
            ..HuntConfig::default()
        }
    }

    fn verdict_of(r: &HuntResult) -> HuntVerdict {
        let report = build_verified_proof_report(
            r.candidates.clone(),
            r.prune_report.clone(),
            &r.evidence,
        );
        let unresolved = count_unresolved_failures(&r.unconfirmed) + report.rejected_candidates.len();
        hunt_verdict_with_unresolved(
            r.execution.valid_probe_executions,
            report.admitted_flakes.len(),
            unresolved,
        )
        .0
    }

    #[test]
    fn baseline_failure_is_excluded_reported_and_zero_probes_is_inconclusive() {
        let classes = vec![class("p.Broken", &["t"], rng_risk())];
        let mut fake = Fake::new(
            &classes,
            Box::new(|_: &ProbeSpec, order: &[String], _: usize| FakeResult::Fail(order.to_vec())),
        );
        let cfg = HuntConfig {
            host_env: Some(("America/Los_Angeles".to_string(), "en_US".to_string())),
            ..cfg_with(&UNLEASH_ARMS)
        };
        let r = run_hunt(&classes, &cfg, &mut fake);
        assert_eq!(r.execution.baseline_failures.len(), 1);
        let bf = &r.execution.baseline_failures[0];
        assert_eq!(bf.class_name, "p.Broken");
        assert_eq!(bf.outcome, "target_failure");
        assert!(bf.triage.contains("host timezone=America/Los_Angeles"), "{}", bf.triage);
        assert_eq!(r.execution.probe_executions, 0);
        assert_eq!(r.execution.classes_baselined, 0);
        assert!(r.candidates.is_empty() && r.unconfirmed.is_empty());
        assert!(r
            .execution
            .unprobed
            .iter()
            .any(|u| u.target == "p.Broken" && u.reason == "baseline failed"));
        // No probe ever targeted the broken class.
        assert!(fake.log.iter().all(|s| s.variant == "baseline"));
        let v = verdict_of(&r);
        assert_eq!(v, HuntVerdict::Inconclusive);
        assert_eq!(v.exit_code(), 2);
    }

    #[test]
    fn host_environment_rebaselines_and_clock_arm_finds_timezone_dependence() {
        let classes = vec![class(
            "p.Zoned",
            &["stamp"],
            RiskVector {
                timers_clocks: 1,
                ..RiskVector::default()
            },
        )];
        // Passes only in America/Los_Angeles (the "author's" zone).
        let mut fake = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, order: &[String], _: usize| {
                if s.timezone.as_deref() == Some("America/Los_Angeles") {
                    FakeResult::Pass
                } else {
                    FakeResult::Fail(order.to_vec())
                }
            }),
        );
        let cfg = HuntConfig {
            host_env: Some(("America/Los_Angeles".to_string(), "en_US".to_string())),
            ..cfg_with(&[ProbeArm::ClockDeadlineMargin])
        };
        let r = run_hunt(&classes, &cfg, &mut fake);
        assert!(r.execution.baseline_failures.is_empty());
        assert_eq!(r.execution.baseline_notes.len(), 1);
        assert_eq!(r.candidates.len(), 1, "{:?}", r.unconfirmed);
        let c = &r.candidates[0];
        assert_eq!(c.test_id, "p.Zoned#stamp");
        assert_eq!(c.category, Some(FlakeCategory::TimezoneDependent));
        assert!(c
            .repro_flags
            .iter()
            .any(|f| f.starts_with("--jvm-arg=-Duser.timezone=")));
        assert_eq!(verdict_of(&r), HuntVerdict::FlakyTestsFound);
    }

    /// Field regression (seeded corpus): `--step-cost-ns 1e9` pushed clean threaded tests past
    /// rewind's 30 s virtual timeout and they were admitted as timing_margin flakes. A virtual
    /// timeout under inflated step cost is an invalid probe; a real assertion failure under a
    /// smaller step cost (sleep used as synchronisation) is still found.
    #[test]
    fn step_cost_virtual_timeout_is_invalid_while_sleep_sync_assertion_is_admitted() {
        let timed = RiskVector {
            threads: 1,
            timers_clocks: 1,
            ..RiskVector::default()
        };
        let classes = vec![
            class("p.Joins", &["work"], timed.clone()),
            class("p.Sleepy", &["t"], timed),
        ];
        let mut fake = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, order: &[String], _: usize| {
                match s.perturbations.step_cost_ns {
                    Some(ns) if ns >= 1_000_000_000 => FakeResult::VirtualTimeout,
                    Some(ns) if ns >= 50_000_000 && order.iter().any(|t| t == "p.Sleepy#t") => {
                        FakeResult::Fail(vec!["p.Sleepy#t".to_string()])
                    }
                    _ => FakeResult::Pass,
                }
            }),
        );
        let r = run_hunt(&classes, &cfg_with(&[ProbeArm::ClockDeadlineMargin]), &mut fake);
        let ids: Vec<&str> = r.candidates.iter().map(|c| c.test_id.as_str()).collect();
        assert_eq!(ids, vec!["p.Sleepy#t"], "{:?}", r.unconfirmed);
        assert_eq!(r.candidates[0].category, Some(FlakeCategory::TimingMargin));
        assert!(r.unconfirmed.iter().all(|u| u.test_id != "p.Joins#work"));
        assert!(r.execution.probes["clock_deadline_margin"].invalid > 0);
    }

    /// Field regression (seeded corpus): the clock unit stopped at its first time-zone hit and
    /// never ran the locale variants, so the locale-dependent tests of the same class were
    /// missed. A unit that stopped at a lead now resumes with its remaining variants.
    #[test]
    fn unit_resumes_after_a_hit_so_locale_failure_behind_timezone_hit_is_found() {
        let classes = vec![class(
            "p.Env",
            &["zone", "loc"],
            RiskVector {
                timers_clocks: 1,
                ..RiskVector::default()
            },
        )];
        let mut fake = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, order: &[String], _: usize| {
                let mut failed = Vec::new();
                // Fails in every non-UTC zone, so the chunk holding Asia/Kolkata and tr_TR
                // stops at Kolkata before reaching tr_TR.
                if s.timezone.as_deref().is_some_and(|t| t != "UTC")
                    && order.iter().any(|t| t == "p.Env#zone")
                {
                    failed.push("p.Env#zone".to_string());
                }
                if s.locale.as_deref() == Some("tr_TR") && order.iter().any(|t| t == "p.Env#loc") {
                    failed.push("p.Env#loc".to_string());
                }
                if failed.is_empty() {
                    FakeResult::Pass
                } else {
                    FakeResult::Fail(failed)
                }
            }),
        );
        let r = run_hunt(&classes, &cfg_with(&[ProbeArm::ClockDeadlineMargin]), &mut fake);
        let found: Vec<(String, Option<FlakeCategory>)> = r
            .candidates
            .iter()
            .map(|c| (c.test_id.clone(), c.category))
            .collect();
        assert!(
            found.contains(&("p.Env#zone".to_string(), Some(FlakeCategory::TimezoneDependent))),
            "{found:?}"
        );
        assert!(
            found.contains(&("p.Env#loc".to_string(), Some(FlakeCategory::LocaleDependent))),
            "{found:?} {:?}",
            r.unconfirmed
        );
        assert_eq!(r.execution.probes["clock_deadline_margin"].hits, 2);
    }

    #[test]
    fn nondex_hit_is_attributed_verified_and_admitted_while_clean_class_is_not() {
        let classes = vec![
            class("p.Hashy", &["a", "b"], rng_risk()),
            class("p.Clean", &["x"], RiskVector::default()),
        ];
        let mut fake = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, order: &[String], _: usize| {
                if s.perturbations.collection_shuffle && order.iter().any(|t| t == "p.Hashy#b") {
                    FakeResult::Fail(vec!["p.Hashy#b".to_string()])
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let r = run_hunt(&classes, &cfg_with(&[ProbeArm::NonDexShuffle]), &mut fake);
        assert_eq!(r.candidates.len(), 1, "{:?}", r.unconfirmed);
        let c = &r.candidates[0];
        assert_eq!(c.test_id, "p.Hashy#b");
        assert_eq!(c.category, Some(FlakeCategory::ImplementationDependent));
        assert_eq!(c.repro_targets, vec!["p.Hashy#b".to_string()]);
        assert!(c.repro_flags.contains(&"--collection-shuffle".to_string()));
        assert_ne!(c.pass_twin_run_id, c.fail_twin_run_id);
        assert!(r.unconfirmed.is_empty());
        let report = build_verified_proof_report(
            r.candidates.clone(),
            r.prune_report.clone(),
            &r.evidence,
        );
        assert_eq!(report.admitted_flakes.len(), 1);
        assert_eq!(r.execution.probes["nondex_shuffle"].hits, 1);
        assert_eq!(verdict_of(&r), HuntVerdict::FlakyTestsFound);
        assert_eq!(HuntVerdict::FlakyTestsFound.exit_code(), 1);
        assert!(r.execution.verification_runs >= 2);
    }

    #[test]
    fn bandit_gives_a_hitting_arm_more_of_a_constrained_budget_deterministically() {
        let classes: Vec<TestClassInfo> = (0..30)
            .map(|i| {
                class(
                    &format!("p.C{i:02}"),
                    &["m"],
                    RiskVector {
                        rng_hash: 1,
                        timers_clocks: 1,
                        ..RiskVector::default()
                    },
                )
            })
            .collect();
        let run = || {
            let mut fake = Fake::new(
                &classes,
                Box::new(|s: &ProbeSpec, order: &[String], _: usize| {
                    if s.perturbations.collection_shuffle {
                        FakeResult::Fail(order.to_vec())
                    } else {
                        FakeResult::Pass
                    }
                }),
            );
            let cfg = HuntConfig {
                budget: 20,
                seeds_per_probe: 1,
                ..cfg_with(&[ProbeArm::NonDexShuffle, ProbeArm::ClockDeadlineMargin])
            };
            run_hunt(&classes, &cfg, &mut fake)
        };
        let r = run();
        let nondex = r.execution.probes["nondex_shuffle"].executed;
        let clock = r.execution.probes["clock_deadline_margin"].executed;
        assert_eq!(nondex + clock, 20);
        assert_eq!(r.execution.stopped_by, "budget");
        assert!(nondex > 2 * clock, "nondex={nondex} clock={clock}");
        assert_eq!(r.execution.probes["clock_deadline_margin"].hits, 0);
        let pulls: BTreeMap<ProbeArm, u64> = r.arm_stats.iter().map(|s| (s.arm, s.pulls)).collect();
        assert_eq!(pulls[&ProbeArm::NonDexShuffle] as usize, nondex);
        // Identical under the same seed.
        let r2 = run();
        assert_eq!(r2.execution.probes, r.execution.probes);
    }

    #[test]
    fn invalid_probes_are_counted_and_never_become_candidates_or_passes() {
        let classes = vec![class("p.Hashy", &["a", "b"], rng_risk())];
        let mut fake = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, _: &[String], _: usize| {
                if s.perturbations.collection_shuffle {
                    FakeResult::Invalid
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let r = run_hunt(&classes, &cfg_with(&[ProbeArm::NonDexShuffle]), &mut fake);
        let arm = &r.execution.probes["nondex_shuffle"];
        assert_eq!(arm.executed, 3);
        assert_eq!(arm.invalid, 3);
        assert_eq!(arm.hits, 0);
        assert_eq!(r.execution.valid_probe_executions, 0);
        assert!(r.candidates.is_empty() && r.unconfirmed.is_empty());
        assert_eq!(verdict_of(&r), HuntVerdict::Inconclusive);
    }

    #[test]
    fn non_reproducible_failure_is_unconfirmed_not_admitted() {
        let classes = vec![class("p.Hashy", &["a", "b"], rng_risk())];
        // Every distinct request fails the first time only.
        let mut fake = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, _: &[String], nth: usize| {
                if s.perturbations.collection_shuffle && nth == 0 {
                    FakeResult::Fail(vec!["p.Hashy#b".to_string()])
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let r = run_hunt(&classes, &cfg_with(&[ProbeArm::NonDexShuffle]), &mut fake);
        assert!(r.candidates.is_empty());
        assert_eq!(r.unconfirmed.len(), 3);
        for (i, u) in r.unconfirmed.iter().enumerate() {
            assert_eq!(u.test_id, "p.Hashy#b");
            assert_eq!(u.variant, format!("collection_shuffle seed={}", 7 + i));
            assert!(u.reason.starts_with("not reproducible"), "{}", u.reason);
            assert!(u.other_run_id.is_some());
        }
        assert_eq!(verdict_of(&r), HuntVerdict::NoFlakesFoundWithinBudget);
        assert_eq!(HuntVerdict::NoFlakesFoundWithinBudget.exit_code(), 0);
    }

    fn order_rule() -> Rule {
        Box::new(|_: &ProbeSpec, order: &[String], _: usize| {
            let mut polluted = false;
            let mut set_up = false;
            let mut failed = Vec::new();
            for t in order {
                match t.as_str() {
                    "p.Od#b_polluter" => polluted = true,
                    "p.Od#a_victim" if polluted => failed.push(t.clone()),
                    "p.Br#s_setter" => set_up = true,
                    "p.Br#t_brittle" if !set_up => failed.push(t.clone()),
                    _ => {}
                }
            }
            if failed.is_empty() {
                FakeResult::Pass
            } else {
                FakeResult::Fail(failed)
            }
        })
    }

    #[test]
    fn order_probes_find_victim_with_polluter_pair_and_brittle_with_setter() {
        let static_risk = RiskVector {
            static_writes: 1,
            static_reads: 1,
            ..RiskVector::default()
        };
        let classes = vec![
            class("p.Od", &["a_victim", "b_polluter", "c_other"], static_risk.clone()),
            class("p.Br", &["s_setter", "t_brittle"], static_risk),
        ];
        let mut fake = Fake::new(&classes, order_rule());
        let r = run_hunt(&classes, &cfg_with(&[ProbeArm::TuscanOrder]), &mut fake);
        let by_id: BTreeMap<&str, &FlakeCandidate> =
            r.candidates.iter().map(|c| (c.test_id.as_str(), c)).collect();
        let victim = by_id.get("p.Od#a_victim").expect("victim admitted");
        assert_eq!(victim.category, Some(FlakeCategory::OrderDependentVictim));
        assert_eq!(victim.polluter.as_deref(), Some("p.Od#b_polluter"));
        assert_eq!(
            victim.repro_targets,
            vec!["p.Od#b_polluter".to_string(), "p.Od#a_victim".to_string()]
        );
        let brittle = by_id.get("p.Br#t_brittle").expect("brittle admitted");
        assert_eq!(brittle.category, Some(FlakeCategory::OrderDependentBrittle));
        assert_eq!(brittle.polluter.as_deref(), Some("p.Br#s_setter"));
        assert_eq!(brittle.repro_targets, vec!["p.Br#t_brittle".to_string()]);
        let report = build_verified_proof_report(
            r.candidates.clone(),
            r.prune_report.clone(),
            &r.evidence,
        );
        assert_eq!(report.admitted_flakes.len(), r.candidates.len());
        assert!(!r.candidates.iter().any(|c| c.test_id.contains("c_other")));
    }

    #[test]
    fn budget_and_time_budget_are_enforced_and_reported() {
        let classes: Vec<TestClassInfo> = (0..3)
            .map(|i| class(&format!("p.H{i}"), &["m"], rng_risk()))
            .collect();
        fn pass() -> Rule {
            Box::new(|_: &ProbeSpec, _: &[String], _: usize| FakeResult::Pass)
        }

        let mut fake = Fake::new(&classes, pass());
        let cfg = HuntConfig {
            budget: 4,
            ..cfg_with(&[ProbeArm::NonDexShuffle])
        };
        let r = run_hunt(&classes, &cfg, &mut fake);
        assert_eq!(r.execution.probe_executions, 4);
        assert_eq!(r.execution.stopped_by, "budget");
        assert_eq!(r.execution.probes["nondex_shuffle"].scheduled, 9);
        assert!(r
            .execution
            .unprobed
            .iter()
            .any(|u| u.reason == "budget" && u.arm == "nondex_shuffle"));
        assert_eq!(verdict_of(&r), HuntVerdict::NoFlakesFoundWithinBudget);

        let mut fake = Fake::new(&classes, pass());
        fake.cost = 1000;
        let cfg = HuntConfig {
            time_budget_ms: 4500,
            ..cfg_with(&[ProbeArm::NonDexShuffle])
        };
        let r = run_hunt(&classes, &cfg, &mut fake);
        assert_eq!(r.execution.baseline_runs, 3);
        assert_eq!(r.execution.probe_executions, 2);
        assert_eq!(r.execution.stopped_by, "time");
        assert_eq!(r.execution.wall_ms, 5000);
        assert!(r.execution.unprobed.iter().any(|u| u.reason == "time"));
    }

    #[test]
    fn plan_lists_units_and_never_schedules_surgical() {
        let classes = vec![
            class("p.Hashy", &["a", "b"], rng_risk()),
            class("p.Pure", &["x"], RiskVector::default()),
        ];
        let (planned, unprobed) = plan_units(&classes, &HuntConfig::default());
        assert!(planned.iter().all(|u| u.arm != "surgical_schedule"));
        assert!(planned
            .iter()
            .any(|u| u.arm == "nondex_shuffle" && u.target == "p.Pure"));
        assert!(unprobed
            .iter()
            .any(|u| u.target == "p.Pure" && u.arm == "pos_schedule"));
        assert!(planned.iter().any(|u| u.kind.starts_with("cross-class")));
        assert_eq!(parse_arm("nondex-shuffle"), Some(ProbeArm::NonDexShuffle));
        assert_eq!(parse_arm("bogus"), None);
    }

    #[test]
    fn order_cross_uses_tuscan_square_covering_all_ordered_pairs() {
        let classes = vec![
            class("p.A", &["m"], RiskVector::default()),
            class("p.B", &["m"], RiskVector::default()),
            class("p.C", &["m"], RiskVector::default()),
            class("p.D", &["m"], RiskVector::default()),
        ];
        let cfg = cfg_with(&[ProbeArm::TuscanOrder]);
        let green: Vec<Option<ClassEnv>> = classes
            .iter()
            .map(|_| {
                Some(ClassEnv {
                    seed: cfg.seed,
                    timezone: None,
                    locale: None,
                })
            })
            .collect();
        let unit = WorkUnit {
            arm: ProbeArm::TuscanOrder,
            kind: UnitKind::OrderCross,
            class_idx: None,
            module: "m".to_string(),
            label: "module m (4 classes)".to_string(),
            priority: 50.0,
            skip: 0,
        };
        let specs = unit_specs(&unit, &classes, &green, &cfg);
        assert_eq!(specs.len(), 4);
        assert_eq!(specs[0].variant, "cross-class order: tuscan row 1/4");
        assert_eq!(specs[3].variant, "cross-class order: tuscan row 4/4");

        // All 4 * 3 = 12 ordered adjacent pairs (u, v) must appear across the Tuscan rows.
        let mut pairs = BTreeSet::new();
        for s in &specs {
            assert_eq!(s.targets.len(), 4);
            for w in s.targets.windows(2) {
                pairs.insert((w[0].clone(), w[1].clone()));
            }
        }
        assert_eq!(pairs.len(), 12, "missing pairs: {pairs:?}");

        // For 3 classes, identity [p.A, p.B, p.C] is retained and all 4 Tuscan rows cover
        // all 3 * 2 = 6 ordered adjacent pairs exclusively from executed specs.
        let classes_3 = classes[..3].to_vec();
        let green_3 = green[..3].to_vec();
        let specs_3 = unit_specs(&unit, &classes_3, &green_3, &cfg);
        assert_eq!(specs_3.len(), 4);
        let identity_3 = vec!["p.A".to_string(), "p.B".to_string(), "p.C".to_string()];
        assert!(specs_3.iter().any(|s| s.targets == identity_3));
        let mut pairs_3 = BTreeSet::new();
        for s in &specs_3 {
            for w in s.targets.windows(2) {
                pairs_3.insert((w[0].clone(), w[1].clone()));
            }
        }
        assert_eq!(pairs_3.len(), 6);

        // For 2 classes, identity [p.A, p.B] is also retained and both pairs are covered.
        let classes_2 = classes[..2].to_vec();
        let green_2 = green[..2].to_vec();
        let specs_2 = unit_specs(&unit, &classes_2, &green_2, &cfg);
        assert_eq!(specs_2.len(), 2);
        let identity_2 = vec!["p.A".to_string(), "p.B".to_string()];
        assert!(specs_2.iter().any(|s| s.targets == identity_2));
        let mut pairs_2 = BTreeSet::new();
        for s in &specs_2 {
            for w in s.targets.windows(2) {
                pairs_2.insert((w[0].clone(), w[1].clone()));
            }
        }
        assert_eq!(pairs_2.len(), 2);

        // Large suites (> 16 classes) are capped at 16 rows.
        let classes_20: Vec<TestClassInfo> = (0..20)
            .map(|i| class(&format!("p.C{i:02}"), &["m"], RiskVector::default()))
            .collect();
        let green_20: Vec<Option<ClassEnv>> = classes_20
            .iter()
            .map(|_| {
                Some(ClassEnv {
                    seed: cfg.seed,
                    timezone: None,
                    locale: None,
                })
            })
            .collect();
        let specs_20 = unit_specs(&unit, &classes_20, &green_20, &cfg);
        assert_eq!(specs_20.len(), 16);
    }

    #[test]
    fn uh01_parallel_chunk_retains_and_investigates_all_actionable_leads() {
        // Chunk size = 4: in the first ClockDeadlineMargin chunk [Midnight, LeapDay, Y2038, Dst],
        // BOTH Midnight (failing p.Multi#t_midnight) AND Y2038 (failing p.Multi#t_y2038) fail.
        // Neither may be dropped when `rest.skip += ran` advances past the chunk.
        let classes = vec![class(
            "p.Multi",
            &["t_midnight", "t_y2038"],
            RiskVector {
                timers_clocks: 1,
                ..RiskVector::default()
            },
        )];
        let mut fake = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, order: &[String], _: usize| {
                let mut failed = Vec::new();
                if s.perturbations.clock_epoch == Some(ClockEpoch::Midnight)
                    && order.iter().any(|t| t == "p.Multi#t_midnight")
                {
                    failed.push("p.Multi#t_midnight".to_string());
                }
                if s.perturbations.clock_epoch == Some(ClockEpoch::Y2038)
                    && order.iter().any(|t| t == "p.Multi#t_y2038")
                {
                    failed.push("p.Multi#t_y2038".to_string());
                }
                if failed.is_empty() {
                    FakeResult::Pass
                } else {
                    FakeResult::Fail(failed)
                }
            }),
        )
        .with_parallelism(4);
        let cfg = HuntConfig {
            seeds_per_probe: 4,
            ..cfg_with(&[ProbeArm::ClockDeadlineMargin])
        };
        let r = run_hunt(&classes, &cfg, &mut fake);
        let ids: BTreeSet<&str> = r.candidates.iter().map(|c| c.test_id.as_str()).collect();
        assert_eq!(
            ids,
            BTreeSet::from(["p.Multi#t_midnight", "p.Multi#t_y2038"]),
            "{:?}",
            r.unconfirmed
        );
        assert_eq!(r.execution.probes["clock_deadline_margin"].hits, 2);
    }

    #[test]
    fn uh01_parallel_tuscan_order_chunk_retains_multiple_victims() {
        let static_risk = RiskVector {
            static_writes: 1,
            static_reads: 1,
            ..RiskVector::default()
        };
        let classes = vec![
            class("p.A", &["m"], static_risk.clone()),
            class("p.B", &["m"], static_risk.clone()),
            class("p.C", &["m"], static_risk.clone()),
            class("p.D", &["m"], static_risk),
        ];
        // A fails when immediately preceded by D (or anywhere after D); C fails after B.
        // With 4 classes in 1 parallel Tuscan chunk, different rows expose p.A#m and p.C#m.
        let mut fake = Fake::new(
            &classes,
            Box::new(|_: &ProbeSpec, order: &[String], _: usize| {
                let mut seen_d = false;
                let mut seen_b = false;
                let mut failed = Vec::new();
                for t in order {
                    match t.as_str() {
                        "p.D#m" => seen_d = true,
                        "p.A#m" if seen_d => failed.push(t.clone()),
                        "p.B#m" => seen_b = true,
                        "p.C#m" if seen_b => failed.push(t.clone()),
                        _ => {}
                    }
                }
                if failed.is_empty() {
                    FakeResult::Pass
                } else {
                    FakeResult::Fail(failed)
                }
            }),
        )
        .with_parallelism(4);
        let r = run_hunt(&classes, &cfg_with(&[ProbeArm::TuscanOrder]), &mut fake);
        let ids: BTreeSet<&str> = r.candidates.iter().map(|c| c.test_id.as_str()).collect();
        assert_eq!(ids, BTreeSet::from(["p.A#m", "p.C#m"]), "{:?}", r.unconfirmed);
    }

    #[test]
    fn uh02_unconfirmed_lead_does_not_suppress_distinct_seed_variant_or_module() {
        // 1) Distinct seeds: seed 7 fails non-reproducibly (nth == 0 only); seed 8 fails reproducibly.
        let classes_seed = vec![class("p.Seeded", &["t"], rng_risk())];
        let mut fake_seed = Fake::new(
            &classes_seed,
            Box::new(|s: &ProbeSpec, order: &[String], nth: usize| {
                if !s.perturbations.collection_shuffle || !order.iter().any(|t| t == "p.Seeded#t")
                {
                    return FakeResult::Pass;
                }
                if (s.seed == 7 && nth == 0) || s.seed == 8 {
                    FakeResult::Fail(vec!["p.Seeded#t".to_string()])
                } else {
                    FakeResult::Pass
                }
            }),
        )
        .with_parallelism(3);
        let r_seed = run_hunt(&classes_seed, &cfg_with(&[ProbeArm::NonDexShuffle]), &mut fake_seed);
        assert_eq!(r_seed.unconfirmed.len(), 1);
        assert_eq!(r_seed.candidates.len(), 1, "{:?}", r_seed.unconfirmed);
        assert_eq!(r_seed.candidates[0].test_id, "p.Seeded#t");
        assert_eq!(r_seed.candidates[0].seed, Some(8));

        // 2) Distinct perturbation variants in same category (TimezoneDependent):
        // Pacific/Kiritimati fails non-reproducibly, while Asia/Kolkata fails reproducibly.
        let classes_var = vec![class(
            "p.Var",
            &["t"],
            RiskVector {
                timers_clocks: 1,
                ..RiskVector::default()
            },
        )];
        let mut fake_var = Fake::new(
            &classes_var,
            Box::new(|s: &ProbeSpec, order: &[String], nth: usize| {
                if !order.iter().any(|t| t == "p.Var#t") {
                    return FakeResult::Pass;
                }
                if (s.timezone.as_deref() == Some("Pacific/Kiritimati") && nth == 0)
                    || s.timezone.as_deref() == Some("Asia/Kolkata")
                {
                    FakeResult::Fail(vec!["p.Var#t".to_string()])
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let r_var = run_hunt(
            &classes_var,
            &cfg_with(&[ProbeArm::ClockDeadlineMargin]),
            &mut fake_var,
        );
        assert_eq!(r_var.unconfirmed.len(), 1);
        assert_eq!(r_var.candidates.len(), 1, "{:?}", r_var.unconfirmed);
        assert_eq!(
            r_var.candidates[0].variant.as_deref(),
            Some("timezone=Asia/Kolkata")
        );

        // 3) Distinct modules with the same test_id: m1 unconfirmed (or confirmed) must never
        // suppress m2's p.Shared#t.
        let mut m1 = class("p.Shared", &["t"], rng_risk());
        m1.module = "m1".to_string();
        let mut m2 = class("p.Shared", &["t"], rng_risk());
        m2.module = "m2".to_string();
        let classes_mod = vec![m1, m2];
        let mut fake_mod = Fake::new(
            &classes_mod,
            Box::new(|s: &ProbeSpec, order: &[String], nth: usize| {
                if !s.perturbations.collection_shuffle || !order.iter().any(|t| t == "p.Shared#t")
                {
                    return FakeResult::Pass;
                }
                if (s.module == "m1" && nth == 0) || s.module == "m2" {
                    FakeResult::Fail(vec!["p.Shared#t".to_string()])
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let r_mod = run_hunt(
            &classes_mod,
            &HuntConfig {
                seeds_per_probe: 1,
                ..cfg_with(&[ProbeArm::NonDexShuffle])
            },
            &mut fake_mod,
        );
        assert_eq!(r_mod.unconfirmed.len(), 1);
        assert_eq!(r_mod.candidates.len(), 1, "{:?}", r_mod.unconfirmed);
        assert_eq!(r_mod.candidates[0].module.as_deref(), Some("m2"));
    }

    #[test]
    fn uh01_identical_class_names_across_modules_never_pair_cross_module_counterfactuals() {
        // Scenario A: m1::p.Shared uses default UTC env, m2::p.Shared needs host_env and reports
        // per-class failure first (empty per-test failed list), forcing method & env lookup by
        // (module, class_name) instead of leaking m1's methods/default env/baseline to m2.
        let mut m1 = class(
            "p.Shared",
            &["m1_only"],
            RiskVector {
                timers_clocks: 1,
                ..RiskVector::default()
            },
        );
        m1.module = "m1".to_string();
        let mut m2 = class(
            "p.Shared",
            &["t"],
            RiskVector {
                timers_clocks: 1,
                ..RiskVector::default()
            },
        );
        m2.module = "m2".to_string();
        let classes_env = vec![m1, m2];
        let mut fake_env = Fake::new(
            &classes_env,
            Box::new(|s: &ProbeSpec, order: &[String], _: usize| {
                if s.module == "m1" {
                    return FakeResult::Pass;
                }
                if s.timezone.as_deref() == Some("America/Los_Angeles") {
                    FakeResult::Pass
                } else if order.iter().any(|t| t == "p.Shared#t") && s.targets[0].contains('#') {
                    FakeResult::Fail(vec!["p.Shared#t".to_string()])
                } else {
                    // Class-level request reports failure without naming a test method.
                    FakeResult::Fail(Vec::new())
                }
            }),
        );
        let cfg_env = HuntConfig {
            host_env: Some(("America/Los_Angeles".to_string(), "en_US".to_string())),
            ..cfg_with(&[ProbeArm::ClockDeadlineMargin])
        };
        let r_env = run_hunt(&classes_env, &cfg_env, &mut fake_env);
        assert_eq!(r_env.candidates.len(), 1, "{:?}", r_env.unconfirmed);
        let c_env = &r_env.candidates[0];
        assert_eq!(c_env.module.as_deref(), Some("m2"));
        assert_eq!(c_env.test_id, "p.Shared#t");
        for run_id in [
            c_env.fail_twin_run_id.as_ref().unwrap(),
            c_env.pass_twin_run_id.as_ref().unwrap(),
            c_env.replay_run_id.as_ref().unwrap(),
        ] {
            assert_eq!(
                r_env.evidence.get(run_id).and_then(|e| e.module.as_deref()),
                Some("m2"),
                "expected run {run_id} to belong to m2"
            );
        }
        let report_env = build_verified_proof_report(
            r_env.candidates.clone(),
            r_env.prune_report.clone(),
            &r_env.evidence,
        );
        assert_eq!(report_env.admitted_flakes.len(), 1);

        // Scenario B: Both m1::p.Shared and m2::p.Shared pass baseline in default env; m2 fails
        // NonDex only in class context (so investigate_perturbation reuses baseline_out). The
        // pass twin MUST be m2's baseline (run0002), never m1's baseline (run0001).
        let mut c1 = class("p.Shared", &["t"], rng_risk());
        c1.module = "m1".to_string();
        let mut c2 = class("p.Shared", &["t"], rng_risk());
        c2.module = "m2".to_string();
        let classes_base = vec![c1, c2];
        let mut fake_base = Fake::new(
            &classes_base,
            Box::new(|s: &ProbeSpec, _: &[String], _: usize| {
                if s.module == "m2"
                    && s.perturbations.collection_shuffle
                    && s.targets == vec!["p.Shared".to_string()]
                {
                    FakeResult::Fail(vec!["p.Shared#t".to_string()])
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let r_base = run_hunt(
            &classes_base,
            &HuntConfig {
                seeds_per_probe: 1,
                ..cfg_with(&[ProbeArm::NonDexShuffle])
            },
            &mut fake_base,
        );
        assert_eq!(r_base.candidates.len(), 1, "{:?}", r_base.unconfirmed);
        let c_base = &r_base.candidates[0];
        assert_eq!(c_base.module.as_deref(), Some("m2"));
        assert_eq!(c_base.pass_twin_run_id.as_deref(), Some("run0002"));
        assert_eq!(
            r_base
                .evidence
                .get("run0002")
                .and_then(|e| e.module.as_deref()),
            Some("m2")
        );
    }

    #[test]
    fn uh02_time_budget_expiry_drains_queued_leads_into_unconfirmed_and_returns_inconclusive() {
        // 1) Time budget expires right as a parallel chunk returns 3 failing probes. All 3
        // queued leads must be drained into `unconfirmed` with run IDs and deadline reason, and
        // the verdict must be Inconclusive (exit code 2), NOT NoFlakesFoundWithinBudget (exit 0).
        let classes = vec![class("p.Timed", &["a"], rng_risk())];
        let mut fake = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, order: &[String], _: usize| {
                if s.perturbations.collection_shuffle && order.iter().any(|t| t == "p.Timed#a") {
                    FakeResult::Fail(vec!["p.Timed#a".to_string()])
                } else {
                    FakeResult::Pass
                }
            }),
        )
        .with_parallelism(3);
        let cfg = HuntConfig {
            time_budget_ms: 400, // 1 baseline (100ms) + 3 parallel probes (300ms) = 400ms
            seeds_per_probe: 3,
            ..cfg_with(&[ProbeArm::NonDexShuffle])
        };
        let r = run_hunt(&classes, &cfg, &mut fake);
        assert_eq!(r.execution.stopped_by, "time");
        assert_eq!(r.execution.valid_probe_executions, 3);
        assert!(r.candidates.is_empty());
        assert_eq!(r.unconfirmed.len(), 3, "{:?}", r.unconfirmed);
        let run_ids: BTreeSet<&str> = r.unconfirmed.iter().map(|u| u.fail_run_id.as_str()).collect();
        assert_eq!(run_ids, BTreeSet::from(["run0002", "run0003", "run0004"]));
        for u in &r.unconfirmed {
            assert_eq!(u.test_id, "p.Timed#a");
            assert_eq!(u.reason, "time budget exhausted before verification");
        }
        let v = verdict_of(&r);
        assert_eq!(v, HuntVerdict::Inconclusive);
        assert_eq!(v.exit_code(), 2);

        // 2) If time budget expires mid-investigation after verifying the first queued lead as
        // non-reproducible, the remaining queued leads must still be drained with deadline reason
        // and the unresolved lead forces Inconclusive.
        let mut fake_mid = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, order: &[String], nth: usize| {
                if s.perturbations.collection_shuffle
                    && nth == 0
                    && order.iter().any(|t| t == "p.Timed#a")
                {
                    FakeResult::Fail(vec!["p.Timed#a".to_string()])
                } else {
                    FakeResult::Pass
                }
            }),
        )
        .with_parallelism(2);
        let cfg_mid = HuntConfig {
            // baseline (100) + 2 probes (200) + 1 attribution run (100) = 400ms >= 400
            time_budget_ms: 400,
            seeds_per_probe: 2,
            ..cfg_with(&[ProbeArm::NonDexShuffle])
        };
        let r_mid = run_hunt(&classes, &cfg_mid, &mut fake_mid);
        assert_eq!(r_mid.execution.stopped_by, "time");
        assert!(r_mid.candidates.is_empty());
        assert_eq!(r_mid.unconfirmed.len(), 2, "{:?}", r_mid.unconfirmed);
        assert!(r_mid
            .unconfirmed
            .iter()
            .all(|u| u.reason == "time budget exhausted before verification" && !u.fail_run_id.is_empty()));
        assert_eq!(verdict_of(&r_mid), HuntVerdict::Inconclusive);
    }

    #[test]
    fn hunt01_invalid_replay_remains_unresolved_and_yields_inconclusive() {
        // Test HarnessError, InstrumentationAbort, and Timeout replays on failing probes:
        // none of them may be marked NotReproduced or yield NoFlakesFoundWithinBudget.
        let classes = vec![class("p.ReplayErr", &["t"], rng_risk())];

        struct CustomReplayExecutor {
            replay_outcome: OutcomeClass,
            replay_failure_kind: Option<&'static str>,
            replay_failure_msg: Option<&'static str>,
            run_seq: usize,
            evidence_log: Vec<ProbeSpec>,
        }
        impl ProbeExecutor for CustomReplayExecutor {
            fn run_batch(&mut self, specs: &[ProbeSpec]) -> Vec<ProbeOutcome> {
                specs
                    .iter()
                    .map(|spec| {
                        self.run_seq += 1;
                        self.evidence_log.push(spec.clone());
                        let is_replay = self
                            .evidence_log
                            .iter()
                            .filter(|s| *s == spec)
                            .count()
                            > 1;
                        if !spec.perturbations.collection_shuffle {
                            return ProbeOutcome {
                                run_id: format!("run{:04}", self.run_seq),
                                outcome: OutcomeClass::TargetPass,
                                event_hash: "sha256:pass".to_string(),
                                target: spec.target_string(),
                                failure_kind: None,
                                failure_message: None,
                                failure_location: None,
                                location_is_framework: true,
                                test_results: vec![TestResult {
                                    test_id: "p.ReplayErr#t".to_string(),
                                    failed: false,
                                }],
                                cost_ms: 10.0,
                            };
                        }
                        if is_replay {
                            ProbeOutcome {
                                run_id: if self.replay_outcome == OutcomeClass::HarnessError {
                                    String::new()
                                } else {
                                    format!("run{:04}", self.run_seq)
                                },
                                outcome: self.replay_outcome,
                                event_hash: "sha256:replay-bad".to_string(),
                                target: spec.target_string(),
                                failure_kind: self.replay_failure_kind.map(str::to_string),
                                failure_message: self.replay_failure_msg.map(str::to_string),
                                failure_location: None,
                                location_is_framework: true,
                                test_results: Vec::new(),
                                cost_ms: 10.0,
                            }
                        } else {
                            ProbeOutcome {
                                run_id: format!("run{:04}", self.run_seq),
                                outcome: OutcomeClass::TargetFailure,
                                event_hash: format!("sha256:fail-{}", spec.seed),
                                target: spec.target_string(),
                                failure_kind: Some("assertion".to_string()),
                                failure_message: Some("AssertionError".to_string()),
                                failure_location: None,
                                location_is_framework: true,
                                test_results: vec![TestResult {
                                    test_id: "p.ReplayErr#t".to_string(),
                                    failed: true,
                                }],
                                cost_ms: 10.0,
                            }
                        }
                    })
                    .collect()
            }
            fn elapsed_ms(&self) -> u64 {
                0
            }
        }

        for (outcome, kind, msg) in [
            (OutcomeClass::HarnessError, Some("harness_error"), Some("spawn failed")),
            (OutcomeClass::InstrumentationAbort, Some("instrumentation_abort"), Some("VerifyError")),
            (OutcomeClass::TargetFailure, Some("timeout"), Some("virtual timeout")),
            (OutcomeClass::EnvironmentFailure, Some("wall_timeout"), Some("wall timeout")),
        ] {
            let mut exec = CustomReplayExecutor {
                replay_outcome: outcome,
                replay_failure_kind: kind,
                replay_failure_msg: msg,
                run_seq: 0,
                evidence_log: Vec::new(),
            };
            let r = run_hunt(
                &classes,
                &HuntConfig {
                    seeds_per_probe: 1,
                    ..cfg_with(&[ProbeArm::NonDexShuffle])
                },
                &mut exec,
            );
            assert!(r.candidates.is_empty());
            assert_eq!(r.unconfirmed.len(), 1);
            let u = &r.unconfirmed[0];
            assert!(
                matches!(u.replay_disposition, Some(ReplayDisposition::Invalid(_))),
                "expected Invalid disposition for {outcome:?}, got {:?}",
                u
            );
            assert!(u.is_unresolved_failure());
            assert_eq!(count_unresolved_failures(&r.unconfirmed), 1);
            let v = verdict_of(&r);
            assert_eq!(v, HuntVerdict::Inconclusive);
            assert_eq!(v.exit_code(), 2);
        }
    }

    #[test]
    fn hunt02_max_tests_per_lead_records_remaining_failing_tests_as_unresolved() {
        // 4 failing tests in one probe with max_tests_per_lead = 2:
        // first 2 are investigated (non-repro on replay); remaining 2 MUST be recorded as
        // UnconfirmedLead with their test_id, source fail_run_id, and "investigation cap exceeded",
        // forcing Inconclusive instead of NoFlakesFoundWithinBudget.
        let classes = vec![class("p.ManyFail", &["t1", "t2", "t3", "t4"], rng_risk())];
        let mut fake = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, order: &[String], nth: usize| {
                if s.perturbations.collection_shuffle && nth == 0 && order.len() == 4 {
                    FakeResult::Fail(order.to_vec())
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let cfg = HuntConfig {
            seeds_per_probe: 1,
            max_tests_per_lead: 2,
            ..cfg_with(&[ProbeArm::NonDexShuffle])
        };
        let r = run_hunt(&classes, &cfg, &mut fake);
        assert!(r.candidates.is_empty());

        let capped: Vec<&UnconfirmedLead> = r
            .unconfirmed
            .iter()
            .filter(|u| u.reason == "investigation cap exceeded")
            .collect();
        assert_eq!(capped.len(), 2, "{:?}", r.unconfirmed);
        let capped_ids: BTreeSet<&str> = capped.iter().map(|u| u.test_id.as_str()).collect();
        assert_eq!(capped_ids, BTreeSet::from(["p.ManyFail#t3", "p.ManyFail#t4"]));
        // Both capped entries must retain the source probe's fail_run_id and be unresolved.
        for u in capped {
            assert_eq!(u.fail_run_id, "run0002");
            assert!(u.is_unresolved_failure());
            assert_eq!(u.replay_disposition, None);
        }
        assert_eq!(verdict_of(&r), HuntVerdict::Inconclusive);

        // Also check order arm (`investigate_order`): failing tests beyond max_tests_per_lead
        // are recorded as "investigation cap exceeded" with source fail_run_id.
        let static_risk = RiskVector {
            static_writes: 1,
            static_reads: 1,
            ..RiskVector::default()
        };
        let order_classes = vec![class("p.ManyOrder", &["o1", "o2", "o3"], static_risk)];
        let mut fake_order = Fake::new(
            &order_classes,
            Box::new(|s: &ProbeSpec, order: &[String], _: usize| {
                if s.perturbations.test_order_seed.is_some() && order.len() == 3 {
                    FakeResult::Fail(order.to_vec())
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let cfg_order = HuntConfig {
            seeds_per_probe: 1,
            max_tests_per_lead: 1,
            ..cfg_with(&[ProbeArm::TuscanOrder])
        };
        let r_order = run_hunt(&order_classes, &cfg_order, &mut fake_order);
        let order_capped: Vec<&UnconfirmedLead> = r_order
            .unconfirmed
            .iter()
            .filter(|u| u.reason == "investigation cap exceeded")
            .collect();
        assert!(
            order_capped.len() >= 2,
            "expected at least 2 capped order leads, got {:?}",
            r_order.unconfirmed
        );
        assert!(order_capped.iter().all(|u| !u.fail_run_id.is_empty() && u.is_unresolved_failure()));

        // Also check deadline drain: max_tests_per_lead must NOT drop failing tests when
        // time budget expires before verification (no expensive verification runs happen).
        let mut fake_deadline = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, order: &[String], _: usize| {
                if s.perturbations.collection_shuffle {
                    FakeResult::Fail(order.to_vec())
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let cfg_deadline = HuntConfig {
            time_budget_ms: 200, // 1 baseline (100ms) + 1 probe (100ms) = 200ms -> deadline drain
            seeds_per_probe: 1,
            max_tests_per_lead: 1,
            ..cfg_with(&[ProbeArm::NonDexShuffle])
        };
        let r_deadline = run_hunt(&classes, &cfg_deadline, &mut fake_deadline);
        let drained_ids: BTreeSet<&str> = r_deadline
            .unconfirmed
            .iter()
            .filter(|u| u.reason == "time budget exhausted before verification")
            .map(|u| u.test_id.as_str())
            .collect();
        assert_eq!(
            drained_ids,
            BTreeSet::from(["p.ManyFail#t1", "p.ManyFail#t2", "p.ManyFail#t3", "p.ManyFail#t4"])
        );
    }

    #[test]
    fn i_stat_11_class_level_fallback_counterfactual_preserves_failing_seed() {
        // Class passes at baseline seed=7 (both perturbed and unperturbed), passes at seed=8,
        // and at seed=9 fails EVEN WITHOUT collection_shuffle (e.g. a seed-only failure, NOT a
        // NonDex flake). Class-level fallback counterfactual MUST run at seed=9 (and fail),
        // rather than reusing baseline_out from seed=7!
        let classes = vec![class("p.SeedFallback", &["a", "b"], rng_risk())];
        let mut fake = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, _: &[String], _: usize| {
                // Only class-level fails at seed=9 (method-level attribution passes so it falls back
                // to the class-level counterfactual).
                if s.seed == 9 && s.targets == vec!["p.SeedFallback".to_string()] {
                    FakeResult::Fail(Vec::new())
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let cfg = HuntConfig {
            seeds_per_probe: 3, // tries seeds 7, 8, 9
            ..cfg_with(&[ProbeArm::NonDexShuffle])
        };
        let r = run_hunt(&classes, &cfg, &mut fake);
        assert!(
            r.candidates.is_empty(),
            "seed=9 unperturbed also fails, so NonDex must not be admitted using seed=7 baseline: {:?}",
            r.candidates
        );
        assert!(
            r.unconfirmed.iter().any(|u| u.reason.contains("no passing counterfactual")),
            "{:?}",
            r.unconfirmed
        );
        // Verify the counterfactual spec actually ran with seed=9 and collection_shuffle=false.
        assert!(fake.log.iter().any(|s| {
            s.seed == 9
                && !s.perturbations.collection_shuffle
                && s.targets == vec!["p.SeedFallback".to_string()]
        }));

        // Conversely, when seed=9 passes unperturbed and fails ONLY with collection_shuffle,
        // the counterfactual must run with seed=9 (not baseline seed=7) and admit the flake!
        let mut fake_valid = Fake::new(
            &classes,
            Box::new(|s: &ProbeSpec, _: &[String], _: usize| {
                if s.seed == 9
                    && s.perturbations.collection_shuffle
                    && s.targets == vec!["p.SeedFallback".to_string()]
                {
                    FakeResult::Fail(vec!["p.SeedFallback#a".to_string()])
                } else {
                    FakeResult::Pass
                }
            }),
        );
        let r_valid = run_hunt(&classes, &cfg, &mut fake_valid);
        assert_eq!(r_valid.candidates.len(), 1, "{:?}", r_valid.unconfirmed);
        let pass_run_id = r_valid.candidates[0].pass_twin_run_id.as_ref().unwrap();
        assert_ne!(pass_run_id, "run0001", "must not reuse baseline seed=7 run");
        assert!(fake_valid.log.iter().any(|s| {
            s.seed == 9
                && !s.perturbations.collection_shuffle
                && s.targets == vec!["p.SeedFallback".to_string()]
        }));
    }

    #[test]
    fn i_stat_16_tuscan_identity_order_exposes_cross_class_polluter() {
        let static_risk = RiskVector {
            static_writes: 1,
            static_reads: 1,
            ..RiskVector::default()
        };
        // 3 classes: p.B#m fails ONLY when immediately preceded by p.A#m, which for n=3 only
        // occurs in the identity row [p.A, p.B, p.C] (or when [p.A, p.B] runs). Wait: in
        // generate_tuscan_square(3): [0,1,2], [2,1,0], [1,2,0], [0,2,1] -> pair (0,1) ONLY
        // appears in row 0 ([0,1,2]), the identity order!
        let classes = vec![
            class("p.A", &["m"], static_risk.clone()),
            class("p.B", &["m"], static_risk.clone()),
            class("p.C", &["m"], static_risk),
        ];
        let mut fake = Fake::new(
            &classes,
            Box::new(|_: &ProbeSpec, order: &[String], _: usize| {
                let mut prev_a = false;
                let mut failed = Vec::new();
                for t in order {
                    if prev_a && t == "p.B#m" {
                        failed.push(t.clone());
                    }
                    prev_a = t == "p.A#m";
                }
                if failed.is_empty() {
                    FakeResult::Pass
                } else {
                    FakeResult::Fail(failed)
                }
            }),
        );
        let r = run_hunt(&classes, &cfg_with(&[ProbeArm::TuscanOrder]), &mut fake);
        assert_eq!(r.candidates.len(), 1, "{:?}", r.unconfirmed);
        assert_eq!(r.candidates[0].test_id, "p.B#m");
        assert_eq!(r.candidates[0].polluter.as_deref(), Some("p.A#m"));
    }

    #[test]
    fn i_stat_23_and_17_risk_unknown_recomputes_prune_ratio_and_enables_probes() {
        let mut unk = class("p.UnknownRisk", &["m1", "m2"], RiskVector::default());
        unk.risk_unknown = true;
        let known_pure = class("p.KnownPure", &["m"], RiskVector::default());
        let classes = vec![unk, known_pure];

        let mut fake = Fake::new(
            &classes,
            Box::new(|_: &ProbeSpec, _: &[String], _: usize| FakeResult::Pass),
        );
        let r = run_hunt(&classes, &HuntConfig::default(), &mut fake);
        assert_eq!(r.prune_report.total_tests, 2);
        assert_eq!(r.prune_report.pruned_pure_tests, vec!["p.KnownPure".to_string()]);
        assert!((r.prune_report.prune_ratio - 0.5).abs() < 1e-12);
        // p.UnknownRisk must be scheduled on schedule and clock probes despite zero static counters.
        assert!(fake
            .log
            .iter()
            .any(|s| s.targets == vec!["p.UnknownRisk".to_string()] && s.strategy == Some(StrategyKind::Conflict)));
        assert!(fake
            .log
            .iter()
            .any(|s| s.targets == vec!["p.UnknownRisk".to_string()] && s.perturbations.clock_chaos));
    }

    #[test]
    fn j_stat_06_class_level_counterfactual_requires_explicit_per_method_pass_evidence() {
        struct ClassCounterfactualExec {
            run_seq: usize,
            baseline_results: Vec<TestResult>,
            order_mode: bool,
        }

        impl ProbeExecutor for ClassCounterfactualExec {
            fn run_batch(&mut self, specs: &[ProbeSpec]) -> Vec<ProbeOutcome> {
                specs
                    .iter()
                    .map(|spec| {
                        self.run_seq += 1;
                        let run_id = format!("run{:04}", self.run_seq);
                        if !self.order_mode {
                            // Perturbation mode (NonDexShuffle):
                            // - p.Ctx class fails p.Ctx#flaky under collection_shuffle
                            // - p.Ctx#flaky alone passes (forcing class-level counterfactual fallback)
                            // - unperturbed p.Ctx passes with configurable test_results
                            if spec.perturbations.collection_shuffle
                                && spec.targets == vec!["p.Ctx".to_string()]
                            {
                                ProbeOutcome {
                                    run_id,
                                    outcome: OutcomeClass::TargetFailure,
                                    event_hash: format!("sha256:fail-{}", spec.seed),
                                    target: spec.target_string(),
                                    failure_kind: Some("assertion".to_string()),
                                    failure_message: Some("AssertionError".to_string()),
                                    failure_location: None,
                                    location_is_framework: true,
                                    test_results: vec![
                                        TestResult {
                                            test_id: "p.Ctx#setup".to_string(),
                                            failed: false,
                                        },
                                        TestResult {
                                            test_id: "p.Ctx#flaky".to_string(),
                                            failed: true,
                                        },
                                    ],
                                    cost_ms: 10.0,
                                }
                            } else if spec.targets == vec!["p.Ctx#flaky".to_string()] {
                                ProbeOutcome {
                                    run_id,
                                    outcome: OutcomeClass::TargetPass,
                                    event_hash: "sha256:pass-method".to_string(),
                                    target: spec.target_string(),
                                    failure_kind: None,
                                    failure_message: None,
                                    failure_location: None,
                                    location_is_framework: false,
                                    test_results: vec![TestResult {
                                        test_id: "p.Ctx#flaky".to_string(),
                                        failed: false,
                                    }],
                                    cost_ms: 10.0,
                                }
                            } else {
                                ProbeOutcome {
                                    run_id,
                                    outcome: OutcomeClass::TargetPass,
                                    event_hash: format!("sha256:pass-class-{}", spec.seed),
                                    target: spec.target_string(),
                                    failure_kind: None,
                                    failure_message: None,
                                    failure_location: None,
                                    location_is_framework: false,
                                    test_results: self.baseline_results.clone(),
                                    cost_ms: 10.0,
                                }
                            }
                        } else {
                            // Order mode (TuscanOrder):
                            // - p.BrCtx#brittle fails alone and after any single setter
                            // - p.BrCtx class passes in baseline and fails in shuffled order
                            if spec.targets == vec!["p.BrCtx".to_string()]
                                && spec.perturbations.test_order_seed.is_none()
                            {
                                ProbeOutcome {
                                    run_id,
                                    outcome: OutcomeClass::TargetPass,
                                    event_hash: "sha256:pass-br-base".to_string(),
                                    target: spec.target_string(),
                                    failure_kind: None,
                                    failure_message: None,
                                    failure_location: None,
                                    location_is_framework: false,
                                    test_results: self.baseline_results.clone(),
                                    cost_ms: 10.0,
                                }
                            } else if spec.targets == vec!["p.BrCtx".to_string()]
                                && spec.perturbations.test_order_seed.is_some()
                            {
                                ProbeOutcome {
                                    run_id,
                                    outcome: OutcomeClass::TargetFailure,
                                    event_hash: "sha256:fail-br-order".to_string(),
                                    target: spec.target_string(),
                                    failure_kind: Some("assertion".to_string()),
                                    failure_message: Some("AssertionError".to_string()),
                                    failure_location: None,
                                    location_is_framework: true,
                                    test_results: vec![TestResult {
                                        test_id: "p.BrCtx#brittle".to_string(),
                                        failed: true,
                                    }],
                                    cost_ms: 10.0,
                                }
                            } else {
                                ProbeOutcome {
                                    run_id,
                                    outcome: OutcomeClass::TargetFailure,
                                    event_hash: format!("sha256:fail-br-{}", spec.target_string()),
                                    target: spec.target_string(),
                                    failure_kind: Some("assertion".to_string()),
                                    failure_message: Some("AssertionError".to_string()),
                                    failure_location: None,
                                    location_is_framework: true,
                                    test_results: vec![TestResult {
                                        test_id: "p.BrCtx#brittle".to_string(),
                                        failed: true,
                                    }],
                                    cost_ms: 10.0,
                                }
                            }
                        }
                    })
                    .collect()
            }

            fn elapsed_ms(&self) -> u64 {
                0
            }
        }

        // 1. Class-level baseline with empty test_results must NOT admit method-level candidate.
        let classes = vec![class("p.Ctx", &["setup", "flaky"], rng_risk())];
        let mut exec_empty = ClassCounterfactualExec {
            run_seq: 0,
            baseline_results: Vec::new(),
            order_mode: false,
        };
        let r_empty = run_hunt(
            &classes,
            &HuntConfig {
                seeds_per_probe: 1,
                ..cfg_with(&[ProbeArm::NonDexShuffle])
            },
            &mut exec_empty,
        );
        assert!(r_empty.candidates.is_empty(), "{:?}", r_empty.candidates);
        assert!(
            r_empty
                .unconfirmed
                .iter()
                .any(|u| u.test_id == "p.Ctx#flaky"
                    && u.reason.contains("did not record p.Ctx#flaky passing")),
            "{:?}",
            r_empty.unconfirmed
        );
        assert_eq!(verdict_of(&r_empty), HuntVerdict::Inconclusive);

        // 2. Class-level baseline recording only sibling method must NOT admit p.Ctx#flaky.
        let mut exec_sibling = ClassCounterfactualExec {
            run_seq: 0,
            baseline_results: vec![TestResult {
                test_id: "p.Ctx#setup".to_string(),
                failed: false,
            }],
            order_mode: false,
        };
        let r_sibling = run_hunt(
            &classes,
            &HuntConfig {
                seeds_per_probe: 1,
                ..cfg_with(&[ProbeArm::NonDexShuffle])
            },
            &mut exec_sibling,
        );
        assert!(r_sibling.candidates.is_empty(), "{:?}", r_sibling.candidates);
        assert!(
            r_sibling
                .unconfirmed
                .iter()
                .any(|u| u.test_id == "p.Ctx#flaky"
                    && u.reason.contains("did not record p.Ctx#flaky passing")),
            "{:?}",
            r_sibling.unconfirmed
        );

        // 3. Class-level baseline explicitly recording p.Ctx#flaky passing IS admitted.
        let mut exec_ok = ClassCounterfactualExec {
            run_seq: 0,
            baseline_results: vec![
                TestResult {
                    test_id: "p.Ctx#setup".to_string(),
                    failed: false,
                },
                TestResult {
                    test_id: "p.Ctx#flaky".to_string(),
                    failed: false,
                },
            ],
            order_mode: false,
        };
        let r_ok = run_hunt(
            &classes,
            &HuntConfig {
                seeds_per_probe: 1,
                ..cfg_with(&[ProbeArm::NonDexShuffle])
            },
            &mut exec_ok,
        );
        assert_eq!(r_ok.candidates.len(), 1, "{:?}", r_ok.unconfirmed);
        assert_eq!(r_ok.candidates[0].test_id, "p.Ctx#flaky");

        // 4. Order arm class-level baseline fallback without per-method pass evidence stays unconfirmed.
        let order_classes = vec![class(
            "p.BrCtx",
            &["s1", "s2", "brittle"],
            RiskVector {
                static_writes: 1,
                static_reads: 1,
                ..RiskVector::default()
            },
        )];
        let mut exec_order_missing = ClassCounterfactualExec {
            run_seq: 0,
            baseline_results: vec![TestResult {
                test_id: "p.BrCtx#s1".to_string(),
                failed: false,
            }],
            order_mode: true,
        };
        let r_order = run_hunt(
            &order_classes,
            &HuntConfig {
                seeds_per_probe: 1,
                ..cfg_with(&[ProbeArm::TuscanOrder])
            },
            &mut exec_order_missing,
        );
        assert!(r_order.candidates.is_empty(), "{:?}", r_order.candidates);
        assert!(
            r_order
                .unconfirmed
                .iter()
                .any(|u| u.test_id == "p.BrCtx#brittle"
                    && u.reason.contains("did not record p.BrCtx#brittle passing")),
            "{:?}",
            r_order.unconfirmed
        );
        assert_eq!(verdict_of(&r_order), HuntVerdict::Inconclusive);
    }

    #[test]
    fn k_stat_06_preserves_failed_tests_and_rejects_unattributed_or_sibling_class_failures() {
        // 1. ProbeOutcome::evidence preserves `failed_tests` while keeping `passed_tests` disjoint.
        let outcome = ProbeOutcome {
            run_id: "r1".to_string(),
            outcome: OutcomeClass::TargetFailure,
            event_hash: "sha256:r1".to_string(),
            target: "p.Suite".to_string(),
            failure_kind: Some("assertion".to_string()),
            failure_message: Some("AssertionError".to_string()),
            failure_location: None,
            location_is_framework: true,
            test_results: vec![
                TestResult {
                    test_id: "p.Suite#healthy".to_string(),
                    failed: false,
                },
                TestResult {
                    test_id: "p.Suite#broken".to_string(),
                    failed: true,
                },
            ],
            cost_ms: 10.0,
        };
        let ev = outcome.evidence(Some("mod-a".to_string()));
        assert_eq!(ev.failed_tests, BTreeSet::from(["p.Suite#broken".to_string()]));
        assert_eq!(ev.passed_tests, BTreeSet::from(["p.Suite#healthy".to_string()]));

        // 2. If `p.Suite` fails in class-level fallback for `p.Suite#healthy` while `p.Suite#broken`
        //    actually failed, OR if replay returns empty test_results on class-level fail_spec,
        //    hunt must reject and never quarantine `p.Suite#healthy`.
        struct ClassFailExec {
            run_seq: usize,
            empty_replay_results: bool,
        }
        impl ProbeExecutor for ClassFailExec {
            fn run_batch(&mut self, specs: &[ProbeSpec]) -> Vec<ProbeOutcome> {
                specs
                    .iter()
                    .map(|spec| {
                        self.run_seq += 1;
                        let run_id = format!("run{:04}", self.run_seq);
                        if spec.perturbations.collection_shuffle && spec.targets == vec!["p.Suite"] {
                            // First call is probe fail; second call is replay.
                            let test_results = if self.empty_replay_results && self.run_seq > 2 {
                                Vec::new()
                            } else {
                                vec![
                                    TestResult {
                                        test_id: "p.Suite#healthy".to_string(),
                                        failed: false,
                                    },
                                    TestResult {
                                        test_id: "p.Suite#broken".to_string(),
                                        failed: true,
                                    },
                                ]
                            };
                            ProbeOutcome {
                                run_id,
                                outcome: OutcomeClass::TargetFailure,
                                event_hash: "sha256:cls-fail".to_string(),
                                target: spec.target_string(),
                                failure_kind: Some("assertion".to_string()),
                                failure_message: Some("AssertionError".to_string()),
                                failure_location: None,
                                location_is_framework: true,
                                test_results,
                                cost_ms: 10.0,
                            }
                        } else if spec.targets == vec!["p.Suite#broken"]
                            && spec.perturbations.collection_shuffle
                        {
                            // Make method-level attribution fail on broken too? No, make broken PASS alone
                            // so hunt uses class-level fallback, AND replay returns empty if configured!
                            ProbeOutcome {
                                run_id,
                                outcome: OutcomeClass::TargetPass,
                                event_hash: "sha256:broken-alone-pass".to_string(),
                                target: spec.target_string(),
                                failure_kind: None,
                                failure_message: None,
                                failure_location: None,
                                location_is_framework: false,
                                test_results: vec![TestResult {
                                    test_id: "p.Suite#broken".to_string(),
                                    failed: false,
                                }],
                                cost_ms: 10.0,
                            }
                        } else {
                            ProbeOutcome {
                                run_id,
                                outcome: OutcomeClass::TargetPass,
                                event_hash: "sha256:cls-pass".to_string(),
                                target: spec.target_string(),
                                failure_kind: None,
                                failure_message: None,
                                failure_location: None,
                                location_is_framework: false,
                                test_results: vec![
                                    TestResult {
                                        test_id: "p.Suite#healthy".to_string(),
                                        failed: false,
                                    },
                                    TestResult {
                                        test_id: "p.Suite#broken".to_string(),
                                        failed: false,
                                    },
                                ],
                                cost_ms: 10.0,
                            }
                        }
                    })
                    .collect()
            }
            fn elapsed_ms(&self) -> u64 {
                0
            }
        }

        let classes = vec![class("p.Suite", &["healthy", "broken"], rng_risk())];
        let mut exec = ClassFailExec {
            run_seq: 0,
            empty_replay_results: true,
        };
        let r = run_hunt(
            &classes,
            &HuntConfig {
                seeds_per_probe: 1,
                ..cfg_with(&[ProbeArm::NonDexShuffle])
            },
            &mut exec,
        );
        assert!(r.candidates.is_empty(), "{:?}", r.candidates);
        assert!(
            r.unconfirmed.iter().any(|u| u.test_id == "p.Suite#broken"
                && u.replay_disposition.is_none()
                && u.reason.contains("did not record per-method failure")),
            "{:?}",
            r.unconfirmed
        );
        assert_eq!(verdict_of(&r), HuntVerdict::Inconclusive);
        // Verify recorded evidence also keeps `failed_tests` populated and excludes `healthy`.
        for ev_item in r.evidence.values() {
            assert!(!ev_item.failed_tests.contains("p.Suite#healthy"));
        }
    }

    #[test]
    fn l_stat_09_timeout_and_wall_timeout_replay_of_assertion_failure_is_rejected() {
        let classes = vec![class("p.TimedReplay", &["t"], rng_risk())];

        struct MatchingHashTimeoutReplayExecutor {
            replay_failure_kind: &'static str,
            run_seq: usize,
            evidence_log: Vec<ProbeSpec>,
        }
        impl ProbeExecutor for MatchingHashTimeoutReplayExecutor {
            fn run_batch(&mut self, specs: &[ProbeSpec]) -> Vec<ProbeOutcome> {
                specs
                    .iter()
                    .map(|spec| {
                        self.run_seq += 1;
                        self.evidence_log.push(spec.clone());
                        let is_replay = self
                            .evidence_log
                            .iter()
                            .filter(|s| *s == spec)
                            .count()
                            > 1;
                        if !spec.perturbations.collection_shuffle {
                            return ProbeOutcome {
                                run_id: format!("run{:04}", self.run_seq),
                                outcome: OutcomeClass::TargetPass,
                                event_hash: "sha256:pass".to_string(),
                                target: spec.target_string(),
                                failure_kind: None,
                                failure_message: None,
                                failure_location: None,
                                location_is_framework: true,
                                test_results: vec![TestResult {
                                    test_id: "p.TimedReplay#t".to_string(),
                                    failed: false,
                                }],
                                cost_ms: 10.0,
                            };
                        }
                        ProbeOutcome {
                            run_id: format!("run{:04}", self.run_seq),
                            outcome: OutcomeClass::TargetFailure,
                            // Even with matching TargetFailure outcome, identical event_hash, and matching test_results,
                            // a timeout/wall_timeout replay of an assertion failure must NEVER verify.
                            event_hash: format!("sha256:fail-{}", spec.seed),
                            target: spec.target_string(),
                            failure_kind: Some(
                                if is_replay {
                                    self.replay_failure_kind
                                } else {
                                    "assertion"
                                }
                                .to_string(),
                            ),
                            failure_message: Some(
                                if is_replay {
                                    "wall timeout reached"
                                } else {
                                    "AssertionError"
                                }
                                .to_string(),
                            ),
                            failure_location: None,
                            location_is_framework: true,
                            test_results: vec![TestResult {
                                test_id: "p.TimedReplay#t".to_string(),
                                failed: true,
                            }],
                            cost_ms: 10.0,
                        }
                    })
                    .collect()
            }
            fn elapsed_ms(&self) -> u64 {
                0
            }
        }

        for replay_kind in ["wall_timeout", "WALL_TIMEOUT", "timeout", "TIMEOUT"] {
            let mut exec = MatchingHashTimeoutReplayExecutor {
                replay_failure_kind: replay_kind,
                run_seq: 0,
                evidence_log: Vec::new(),
            };
            let r = run_hunt(
                &classes,
                &HuntConfig {
                    seeds_per_probe: 1,
                    ..cfg_with(&[ProbeArm::NonDexShuffle])
                },
                &mut exec,
            );
            assert!(
                r.candidates.is_empty(),
                "replay failure_kind={replay_kind} must NEVER be accepted as replay_verified=true: {:?}",
                r.candidates
            );
            assert_eq!(r.unconfirmed.len(), 1);
            assert!(
                matches!(
                    r.unconfirmed[0].replay_disposition,
                    Some(ReplayDisposition::Invalid(_))
                ),
                "expected ReplayDisposition::Invalid for {replay_kind}, got {:?}",
                r.unconfirmed[0]
            );
            assert_eq!(verdict_of(&r), HuntVerdict::Inconclusive);
        }
    }
}
