use crate::fault_spec::FaultRule;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    Python,
    Jvm,
}

impl fmt::Display for RuntimeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuntimeKind::Python => write!(f, "python"),
            RuntimeKind::Jvm => write!(f, "jvm"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyKind {
    Pct,
    Random,
    Wakeup,
    #[serde(rename = "pct-sync", alias = "pct_sync")]
    PctSync,
    Conflict,
    Starve,
    Exhaustive,
    Guided,
    /// BCI-targeted scheduling (`RewindScheduler.Strategy.SURGICAL`, rewindpy `"surgical"`).
    Surgical,
    Replay,
    Fork,
}

impl fmt::Display for StrategyKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StrategyKind::Pct => write!(f, "pct"),
            StrategyKind::Random => write!(f, "random"),
            StrategyKind::Wakeup => write!(f, "wakeup"),
            StrategyKind::PctSync => write!(f, "pct-sync"),
            StrategyKind::Conflict => write!(f, "conflict"),
            StrategyKind::Starve => write!(f, "starve"),
            StrategyKind::Exhaustive => write!(f, "exhaustive"),
            StrategyKind::Guided => write!(f, "guided"),
            StrategyKind::Surgical => write!(f, "surgical"),
            StrategyKind::Replay => write!(f, "replay"),
            StrategyKind::Fork => write!(f, "fork"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Pass,
    Fail,
    Deadlock,
    Timeout,
    Divergence,
    UnmanagedError,
    Error,
    HarnessError,
}

impl RunStatus {
    pub fn is_pass(self) -> bool {
        matches!(self, RunStatus::Pass)
    }

    pub fn is_harness_error(self) -> bool {
        matches!(self, RunStatus::HarnessError)
    }

    pub fn is_test_failure(self) -> bool {
        matches!(self, RunStatus::Fail | RunStatus::Deadlock | RunStatus::Timeout)
    }

    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pass" => Some(RunStatus::Pass),
            "fail" => Some(RunStatus::Fail),
            "deadlock" => Some(RunStatus::Deadlock),
            "timeout" => Some(RunStatus::Timeout),
            "divergence" => Some(RunStatus::Divergence),
            "unmanaged_error" => Some(RunStatus::UnmanagedError),
            "error" => Some(RunStatus::Error),
            "harness_error" | "harness-error" => Some(RunStatus::HarnessError),
            _ => None,
        }
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunStatus::Pass => write!(f, "pass"),
            RunStatus::Fail => write!(f, "fail"),
            RunStatus::Deadlock => write!(f, "deadlock"),
            RunStatus::Timeout => write!(f, "timeout"),
            RunStatus::Divergence => write!(f, "divergence"),
            RunStatus::UnmanagedError => write!(f, "unmanaged_error"),
            RunStatus::Error => write!(f, "error"),
            RunStatus::HarnessError => write!(f, "harness_error"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EventKind {
    RunStart,
    ThreadCreate,
    ThreadStart,
    ThreadEnd,
    Step,
    SyncTry,
    SyncAcquire,
    SyncBlock,
    SyncRelease,
    Sleep,
    ClockJump,
    Random,
    MemRead,
    MemWrite,
    Unmanaged,
    ExternalIo,
    Deadlock,
    Timeout,
    RunEnd,
}

impl EventKind {
    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "RUN_START" => Some(EventKind::RunStart),
            "THREAD_CREATE" => Some(EventKind::ThreadCreate),
            "THREAD_START" => Some(EventKind::ThreadStart),
            "THREAD_END" => Some(EventKind::ThreadEnd),
            "STEP" => Some(EventKind::Step),
            "SYNC_TRY" => Some(EventKind::SyncTry),
            "SYNC_ACQUIRE" => Some(EventKind::SyncAcquire),
            "SYNC_BLOCK" => Some(EventKind::SyncBlock),
            "SYNC_RELEASE" => Some(EventKind::SyncRelease),
            "SLEEP" => Some(EventKind::Sleep),
            "CLOCK_JUMP" => Some(EventKind::ClockJump),
            "RANDOM" => Some(EventKind::Random),
            "MEM_READ" => Some(EventKind::MemRead),
            "MEM_WRITE" => Some(EventKind::MemWrite),
            "UNMANAGED" => Some(EventKind::Unmanaged),
            "EXTERNAL_IO" => Some(EventKind::ExternalIo),
            "DEADLOCK" => Some(EventKind::Deadlock),
            "TIMEOUT" => Some(EventKind::Timeout),
            "RUN_END" => Some(EventKind::RunEnd),
            _ => None,
        }
    }
}

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            EventKind::RunStart => "RUN_START",
            EventKind::ThreadCreate => "THREAD_CREATE",
            EventKind::ThreadStart => "THREAD_START",
            EventKind::ThreadEnd => "THREAD_END",
            EventKind::Step => "STEP",
            EventKind::SyncTry => "SYNC_TRY",
            EventKind::SyncAcquire => "SYNC_ACQUIRE",
            EventKind::SyncBlock => "SYNC_BLOCK",
            EventKind::SyncRelease => "SYNC_RELEASE",
            EventKind::Sleep => "SLEEP",
            EventKind::ClockJump => "CLOCK_JUMP",
            EventKind::Random => "RANDOM",
            EventKind::MemRead => "MEM_READ",
            EventKind::MemWrite => "MEM_WRITE",
            EventKind::Unmanaged => "UNMANAGED",
            EventKind::ExternalIo => "EXTERNAL_IO",
            EventKind::Deadlock => "DEADLOCK",
            EventKind::Timeout => "TIMEOUT",
            EventKind::RunEnd => "RUN_END",
        };
        write!(f, "{s}")
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CanonicalEvent {
    pub step: u64,
    pub t: u64,
    pub tid: String,
    pub kind: EventKind,
    pub op: String,
    pub loc: String,
    pub res: String,
    pub detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocationInfo {
    pub file: String,
    pub line: Option<u32>,
    pub function: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeadlockEdge {
    pub thread: String,
    pub holds: Vec<String>,
    pub waits_for: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeadlockInfo {
    pub cycle: Vec<DeadlockEdge>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DivergenceInfo {
    pub step: u64,
    pub expected: String,
    pub actual: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureInfo {
    pub kind: String,
    pub message: String,
    pub step: Option<u64>,
    pub thread: Option<String>,
    pub location: Option<LocationInfo>,
    pub deadlock: Option<DeadlockInfo>,
    pub divergence: Option<DivergenceInfo>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn default_some_true() -> Option<bool> {
    Some(true)
}

fn is_none_or_true(v: &Option<bool>) -> bool {
    v.unwrap_or(true)
}

/// Deterministic virtual-clock epoch preset for boundary/overflow testing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockEpoch {
    Midnight,
    LeapDay,
    Y2038,
    Dst,
}

impl ClockEpoch {
    /// Canonical snake_case string name for this clock epoch.
    pub fn as_str(self) -> &'static str {
        match self {
            ClockEpoch::Midnight => "midnight",
            ClockEpoch::LeapDay => "leap_day",
            ClockEpoch::Y2038 => "y2038",
            ClockEpoch::Dst => "dst",
        }
    }

    /// Parse a clock epoch name (case-insensitive; accepts `leap_day` and `leap-day`).
    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "midnight" => Some(ClockEpoch::Midnight),
            "leap_day" | "leap-day" => Some(ClockEpoch::LeapDay),
            "y2038" => Some(ClockEpoch::Y2038),
            "dst" => Some(ClockEpoch::Dst),
            _ => None,
        }
    }
}

impl fmt::Display for ClockEpoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Policy for handling unmanaged JVM threads outside Rewind's managed pools.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnmanagedPolicy {
    Adopt,
    Ignore,
    Fail,
}

impl UnmanagedPolicy {
    /// Canonical `snake_case` string name for this unmanaged-thread policy.
    pub fn as_str(self) -> &'static str {
        match self {
            UnmanagedPolicy::Adopt => "adopt",
            UnmanagedPolicy::Ignore => "ignore",
            UnmanagedPolicy::Fail => "fail",
        }
    }

    /// Parse an unmanaged-thread policy name (case-insensitive).
    pub fn from_str_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "adopt" => Some(UnmanagedPolicy::Adopt),
            "ignore" => Some(UnmanagedPolicy::Ignore),
            "fail" => Some(UnmanagedPolicy::Fail),
            _ => None,
        }
    }
}

impl fmt::Display for UnmanagedPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Opt-in deterministic environment and runtime perturbation flags.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerturbationConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preempt_on: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub clock_chaos: bool,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "clockEpochPreset")]
    pub clock_epoch: Option<ClockEpoch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_epoch_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub listdir_shuffle: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hermetic_fs: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fail_on_unhermetic_fs: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub scrub_env: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub gc_chaos: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_order_seed: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub check_state_leak: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detect_subprocess: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detect_lock_cycles: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detect_races: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub check_resource_leaks: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cancel_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub seed_entropy: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub spurious_wakeups: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stale_reads: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub timeout_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub interrupt_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub collection_shuffle: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub check_static_mutation: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detect_port_leaks: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detect_check_then_act: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detect_fragile_asserts: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub shuffle_classpath: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_cost_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_jitter_pct: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fail_on_unmanaged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmanaged_policy: Option<UnmanagedPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_descriptors: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_delay_max_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fault_specs: Vec<FaultRule>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub sql_row_shuffle: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detect_fs_case_mismatch: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub check_obstruction_freedom: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub tz_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub locale_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fs_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub dns_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub net_record: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub net_replay: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub propagate_children: bool,
    /// Per-site sleep scaling (`0x`, `2x`, `never`, `starve`; JVM also takes any `<n>x`), exported to the
    /// worker as `REWIND_SLEEP_SCALE`. Recorded so `replay`/`fork` of a sleep-sweep probe re-applies it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_scale_factor: Option<String>,
    /// Sleep-site filter for [`Self::sleep_scale_factor`] (`File.java:line`; absent = every site),
    /// exported as `REWIND_SLEEP_SITE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_scale_site: Option<String>,
    /// Effective scheduler calibration the worker received (record-only: `run.json` key
    /// `calibration`). Not a perturbation: ignored by [`PerturbationConfig::is_default`],
    /// `hash::feed_perturbations` (so `inputsHash` and cache keys are unchanged), and never
    /// copied into the worker config.
    #[serde(default, skip_serializing_if = "RunCalibration::is_empty")]
    pub calibration: RunCalibration,
}

/// Effective PCT/conflict calibration handed to a worker (`pctHorizon`, conflict sites,
/// concurrent step window), recorded in `run.json` so a run's schedule inputs are auditable.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunCalibration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pct_horizon: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_concurrent_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_concurrent_step: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub conflict_site_count: u64,
    /// Lowercase SHA-256 hex of the conflict sites joined with `\n` (absent when there are none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_sites_digest: Option<String>,
}

impl RunCalibration {
    /// Build the record of an effective calibration from the values given to a worker.
    pub fn from_parts(
        pct_horizon: Option<u64>,
        conflict_sites: &[String],
        first_concurrent_step: Option<u64>,
        last_concurrent_step: Option<u64>,
    ) -> Self {
        Self {
            pct_horizon,
            first_concurrent_step,
            last_concurrent_step,
            conflict_site_count: conflict_sites.len() as u64,
            conflict_sites_digest: (!conflict_sites.is_empty())
                .then(|| crate::hash::sha256_hex(conflict_sites.join("\n").as_bytes())),
        }
    }

    /// `true` when no calibration was applied.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

impl PerturbationConfig {
    /// Returns `true` iff every perturbation option is disabled/unset.
    pub fn is_default(&self) -> bool {
        !self.clock_chaos
            && self.clock_epoch.is_none()
            && self.clock_epoch_ms.is_none()
            && !self.listdir_shuffle
            && !self.hermetic_fs
            && !self.fail_on_unhermetic_fs
            && !self.scrub_env
            && !self.gc_chaos
            && self.test_order_seed.is_none()
            && !self.check_state_leak
            && !self.detect_subprocess
            && !self.detect_lock_cycles
            && !self.detect_races
            && !self.check_resource_leaks
            && !self.cancel_chaos
            && !self.seed_entropy
            && !self.spurious_wakeups
            && !self.stale_reads
            && !self.timeout_chaos
            && !self.interrupt_chaos
            && !self.collection_shuffle
            && !self.check_static_mutation
            && !self.detect_port_leaks
            && !self.detect_check_then_act
            && !self.detect_fragile_asserts
            && !self.shuffle_classpath
            && self.step_cost_ns.is_none()
            && self.sleep_jitter_pct.is_none()
            && !self.fail_on_unmanaged
            && self.unmanaged_policy.is_none()
            && self.executor_descriptors.is_none()
            && self.queue_delay_max_ms.is_none()
            && self.fault_specs.is_empty()
            && !self.sql_row_shuffle
            && !self.detect_fs_case_mismatch
            && !self.check_obstruction_freedom
            && !self.tz_chaos
            && !self.locale_chaos
            && !self.fs_chaos
            && !self.dns_chaos
            && !self.net_record
            && !self.net_replay
            && !self.propagate_children
            && self.sleep_scale_factor.is_none()
            && self.sleep_scale_site.is_none()
    }
}

fn default_granularity() -> String {
    "full".to_string()
}

fn is_default_granularity(g: &str) -> bool {
    g.is_empty() || g == "full"
}

pub const CLI_PROTOCOL_VERSION: u32 = 1;
pub const DEFAULT_VIRTUAL_CPUS: u32 = 4;
pub const DEFAULT_TIMEZONE: &str = "UTC";
pub const DEFAULT_LOCALE: &str = "ROOT";
pub const DEFAULT_WALL_TIMEOUT_MS: u64 = 120_000;

pub fn default_virtual_cpus() -> u32 {
    DEFAULT_VIRTUAL_CPUS
}

pub fn default_timezone() -> String {
    DEFAULT_TIMEZONE.to_string()
}

pub fn default_locale() -> String {
    DEFAULT_LOCALE.to_string()
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockerInfo {
    #[serde(default)]
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "class_name")]
    pub class_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "exception_type")]
    pub exception_type: Option<String>,
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "stack_top")]
    pub stack_top: Option<String>,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Runtime telemetry emitted by the Rewind agent/fault interceptor into `fault-telemetry.json`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultTelemetry {
    #[serde(default)]
    pub configured: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize", alias = "rule_count")]
    pub rule_count: usize,
    #[serde(default, alias = "target_call_reached")]
    pub target_call_reached: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64", alias = "target_call_count")]
    pub target_call_count: u64,
    #[serde(default, alias = "fault_matched")]
    pub fault_matched: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64", alias = "fault_match_count")]
    pub fault_match_count: u64,
    #[serde(default, alias = "fault_injected")]
    pub fault_injected: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64", alias = "fault_inject_count")]
    pub fault_inject_count: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty", alias = "matched_rules")]
    pub matched_rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", alias = "observed_calls")]
    pub observed_calls: Vec<String>,
}

impl FaultTelemetry {
    /// Read and deserialize a `FaultTelemetry` JSON file from disk.
    pub fn read_from_file(path: &std::path::Path) -> anyhow::Result<Self> {
        use anyhow::Context;
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read fault telemetry file {}", path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("invalid fault telemetry file {}", path.display()))
    }

    /// Read `fault-telemetry.json` from a run directory, returning `Ok(None)` if absent.
    pub fn read_from_run_dir(run_dir: &std::path::Path) -> anyhow::Result<Option<Self>> {
        let path = run_dir.join(crate::fault_spec::FAULT_TELEMETRY_FILENAME);
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(Self::read_from_file(&path)?))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpectedSignature {
    #[serde(default, skip_serializing_if = "Vec::is_empty", alias = "stack_contains")]
    pub stack_contains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", alias = "assertion_contains")]
    pub assertion_contains: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "rpc_status")]
    pub rpc_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "rpc_method")]
    pub rpc_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "exception_type")]
    pub exception_type: Option<String>,
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

impl ExpectedSignature {
    pub fn is_empty(&self) -> bool {
        self.stack_contains.is_empty()
            && self.assertion_contains.is_empty()
            && self
                .rpc_status
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            && self
                .rpc_method
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            && self
                .exception_type
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
    }

    pub fn parse_expr(&mut self, expr: &str) {
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(rest) = strip_prefix_ci(trimmed, "stack:") {
            let val = rest.trim();
            if !val.is_empty() {
                self.stack_contains.push(val.to_string());
            }
        } else if let Some(rest) = strip_prefix_ci(trimmed, "assertion:")
            .or_else(|| strip_prefix_ci(trimmed, "assert:"))
        {
            let val = rest.trim();
            if !val.is_empty() {
                self.assertion_contains.push(val.to_string());
            }
        } else if let Some(rest) = strip_prefix_ci(trimmed, "exception:")
            .or_else(|| strip_prefix_ci(trimmed, "exc:"))
        {
            let val = rest.trim();
            if !val.is_empty() {
                self.exception_type = Some(val.to_string());
            }
        } else if let Some(rest) = strip_prefix_ci(trimmed, "rpc_method:") {
            let val = rest.trim();
            if !val.is_empty() {
                self.rpc_method = Some(val.to_string());
            }
        } else if let Some(rest) = strip_prefix_ci(trimmed, "rpc_status:")
            .or_else(|| strip_prefix_ci(trimmed, "rpc:"))
        {
            let val = rest.trim();
            if !val.is_empty() {
                self.rpc_status = Some(val.to_string());
            }
        } else {
            self.assertion_contains.push(trimmed.to_string());
        }
    }

    pub fn from_exprs(exprs: &[String]) -> Self {
        let mut sig = Self::default();
        for expr in exprs {
            sig.parse_expr(expr);
        }
        sig
    }

    pub fn from_file(path: &std::path::Path) -> anyhow::Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            anyhow::anyhow!(
                "failed to read expected signature file {}: {e}",
                path.display()
            )
        })?;
        let trimmed = raw.trim();
        if trimmed.starts_with('{') {
            let sig: ExpectedSignature = serde_json::from_str(trimmed).map_err(|e| {
                anyhow::anyhow!(
                    "failed to parse JSON expected signature {}: {e}",
                    path.display()
                )
            })?;
            return Ok(sig);
        }
        let mut sig = Self::default();
        for line in raw.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            sig.parse_expr(t);
        }
        Ok(sig)
    }

    pub fn merge(&mut self, other: ExpectedSignature) {
        self.stack_contains.extend(other.stack_contains);
        self.assertion_contains.extend(other.assertion_contains);
        if other.rpc_status.is_some() {
            self.rpc_status = other.rpc_status;
        }
        if other.rpc_method.is_some() {
            self.rpc_method = other.rpc_method;
        }
        if other.exception_type.is_some() {
            self.exception_type = other.exception_type;
        }
    }

    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(exc) = self.exception_type.as_deref().filter(|s| !s.trim().is_empty()) {
            parts.push(format!("exception:{exc}"));
        }
        for s in &self.stack_contains {
            if !s.trim().is_empty() {
                parts.push(format!("stack:{s}"));
            }
        }
        for a in &self.assertion_contains {
            if !a.trim().is_empty() {
                parts.push(format!("assert:{a}"));
            }
        }
        if let Some(st) = self.rpc_status.as_deref().filter(|s| !s.trim().is_empty()) {
            parts.push(format!("rpc:{st}"));
        }
        if let Some(m) = self.rpc_method.as_deref().filter(|s| !s.trim().is_empty()) {
            parts.push(format!("rpc_method:{m}"));
        }
        parts.join(" & ")
    }

    pub fn matches_run(&self, record: &RunRecord) -> bool {
        if self.is_empty() || record.status.is_pass() {
            return false;
        }

        let fail_kind = record
            .failure
            .as_ref()
            .map(|f| f.kind.to_ascii_lowercase())
            .unwrap_or_default();
        let fail_msg = record
            .failure
            .as_ref()
            .map(|f| f.message.to_ascii_lowercase())
            .unwrap_or_default();
        let fail_loc = record
            .failure
            .as_ref()
            .and_then(|f| f.location.as_ref())
            .map(|l| {
                format!(
                    "{} {} {}",
                    l.file,
                    l.line.map(|n| n.to_string()).unwrap_or_default(),
                    l.function.as_deref().unwrap_or_default()
                )
                .to_ascii_lowercase()
            })
            .unwrap_or_default();

        let blocker_exc = record
            .first_blocker
            .as_ref()
            .and_then(|b| b.exception_type.as_deref())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let blocker_msg = record
            .first_blocker
            .as_ref()
            .map(|b| b.message.to_ascii_lowercase())
            .unwrap_or_default();
        let blocker_stack = record
            .first_blocker
            .as_ref()
            .and_then(|b| b.stack_top.as_deref())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let blocker_class = record
            .first_blocker
            .as_ref()
            .and_then(|b| b.class_name.as_deref())
            .unwrap_or_default()
            .to_ascii_lowercase();

        let telemetry_calls: Vec<String> = record
            .fault_telemetry
            .as_ref()
            .map(|t| {
                t.observed_calls
                    .iter()
                    .map(|s| s.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let telemetry_rules: Vec<String> = record
            .fault_telemetry
            .as_ref()
            .map(|t| {
                t.matched_rules
                    .iter()
                    .map(|s| s.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();

        if let Some(exc) = self
            .exception_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let needle = exc.to_ascii_lowercase();
            if !fail_kind.contains(&needle)
                && !fail_msg.contains(&needle)
                && !blocker_exc.contains(&needle)
            {
                return false;
            }
        }

        if !self.stack_contains.is_empty() {
            let stack_haystack =
                format!("{fail_msg}\n{fail_loc}\n{blocker_stack}\n{blocker_class}");
            for item in &self.stack_contains {
                let needle = item.trim().to_ascii_lowercase();
                if !needle.is_empty() && !stack_needle_matches_haystack(&needle, &stack_haystack) {
                    return false;
                }
            }
        }

        if !self.assertion_contains.is_empty() {
            let assert_haystack =
                format!("{fail_kind}\n{fail_msg}\n{blocker_msg}\n{blocker_stack}");
            for item in &self.assertion_contains {
                let needle = item.trim().to_ascii_lowercase();
                if !needle.is_empty() && !assert_haystack.contains(&needle) {
                    return false;
                }
            }
        }

        if let Some(st) = self
            .rpc_status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let needle = st.to_ascii_lowercase();
            if !fail_msg.contains(&needle) && !fail_kind.contains(&needle) {
                return false;
            }
        }

        if let Some(m) = self
            .rpc_method
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let needle = m.to_ascii_lowercase();
            let in_calls = telemetry_calls.iter().any(|c| c.contains(&needle));
            let in_rules = telemetry_rules.iter().any(|r| r.contains(&needle));
            if !fail_msg.contains(&needle) && !in_calls && !in_rules {
                return false;
            }
        }

        true
    }
}

fn find_py_ext_end(s: &str) -> Option<usize> {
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

fn extract_python_frame_parts(s: &str) -> Option<(&str, Option<&str>, Option<&str>)> {
    let py_end = find_py_ext_end(s)?;
    let before_ext = &s[..py_end];
    let file_basename = before_ext
        .rsplit(['/', '\\', '"', '\'', ' ', '\t'])
        .next()
        .filter(|b| b.ends_with(".py") && b.len() > 3)?;
    let rest = s[py_end..].trim();
    if rest.is_empty() {
        return Some((file_basename, None, None));
    }

    if let Some(after_colon) = rest.strip_prefix(':') {
        let mut parts = after_colon.splitn(2, ':');
        let first = parts.next().unwrap_or_default().trim();
        let second = parts.next().map(str::trim).filter(|v| !v.is_empty());
        if !first.is_empty() && first.chars().all(|c| c.is_ascii_digit()) {
            return Some((file_basename, Some(first), second));
        }
        return Some((file_basename, None, (!first.is_empty()).then_some(first)));
    }

    if let Some(line_pos) = rest.find("line ") {
        let after_line = rest[line_pos + 5..].trim_start();
        let digits_len = after_line
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let line = (digits_len > 0).then_some(&after_line[..digits_len]);
        let func = after_line[digits_len..]
            .find(" in ")
            .map(|in_pos| after_line[digits_len + in_pos + 4..].trim())
            .filter(|f| !f.is_empty());
        return Some((file_basename, line, func));
    }

    let mut tokens = rest.split_whitespace();
    let first = tokens.next();
    let second = tokens.next();
    match first {
        Some(tok) if tok.chars().all(|c| c.is_ascii_digit()) => {
            Some((file_basename, Some(tok), second))
        }
        Some(tok) => Some((file_basename, None, Some(tok))),
        None => Some((file_basename, None, None)),
    }
}

fn contains_line_number(haystack: &str, line: &str) -> bool {
    if line.is_empty() {
        return true;
    }
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(line) {
        let start = offset + rel;
        let end = start + line.len();
        let prev_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| matches!(c, ':' | ' ' | '\t' | '\n'));
        let next_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        if prev_ok && next_ok {
            return true;
        }
        offset = end;
    }
    false
}

fn stack_needle_matches_haystack(needle: &str, haystack: &str) -> bool {
    if haystack.contains(needle) {
        return true;
    }
    let needle_slash = needle.replace('\\', "/");
    let haystack_slash = haystack.replace('\\', "/");
    if haystack_slash.contains(&needle_slash) {
        return true;
    }
    let needle_space = needle_slash.replace(':', " ");
    let haystack_space = haystack_slash.replace(':', " ");
    if haystack_space.contains(&needle_space) {
        return true;
    }
    if let Some((file_base, line_opt, func_opt)) = extract_python_frame_parts(&needle_slash) {
        let file_ok = haystack_slash.contains(file_base);
        let func_ok = func_opt.is_none_or(|f| haystack_slash.contains(f));
        let line_ok = line_opt.is_none_or(|l| contains_line_number(&haystack_slash, l));
        return file_ok && func_ok && line_ok;
    }
    false
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub format_version: u32,
    pub run_id: String,
    pub runtime: RuntimeKind,
    pub runtime_version: String,
    pub target: String,
    pub command: Vec<String>,
    pub inputs_hash: String,
    pub strategy: StrategyKind,
    pub seed: u64,
    pub depth: u32,
    pub max_steps: u64,
    pub timeout_virtual_ns: u64,
    pub parent_run_id: Option<String>,
    pub fork_from_step: Option<u64>,
    pub status: RunStatus,
    pub exit_code: i32,
    #[serde(default)]
    pub steps: u64,
    pub virtual_time_ns: u64,
    pub event_count: u64,
    pub event_hash: String,
    pub failure: Option<FailureInfo>,
    pub started_at_utc: String,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detect_external_io: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fail_on_external_io: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fault_inject: Vec<String>,
    #[serde(default = "default_granularity", skip_serializing_if = "is_default_granularity")]
    pub granularity: String,
    #[serde(default = "default_virtual_cpus")]
    pub virtual_cpus: u32,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default = "default_locale")]
    pub locale: String,
    #[serde(default = "default_some_true", skip_serializing_if = "is_none_or_true")]
    pub replayable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmanaged_threads_observed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmanaged_thread_names: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "target_entry")]
    pub target_entry: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "assertion_entry")]
    pub assertion_entry: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "causal_boundary_reached")]
    pub causal_boundary_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "valid_completion")]
    pub valid_completion: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "first_blocker")]
    pub first_blocker: Option<BlockerInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "fault_telemetry")]
    pub fault_telemetry: Option<FaultTelemetry>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "perturbation_induced")]
    pub perturbation_induced: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "perturbation_kind")]
    pub perturbation_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "signature_matched")]
    pub signature_matched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "matched_signature")]
    pub matched_signature: Option<String>,
    #[serde(flatten, default)]
    pub perturbations: PerturbationConfig,
}

impl RunRecord {
    pub fn target_kind(&self) -> Option<&str> {
        self.perturbations.target_kind.as_deref()
    }
    pub fn set_target_kind(&mut self, value: Option<String>) {
        self.perturbations.target_kind = value;
    }

    pub fn preempt_on(&self) -> Option<&str> {
        self.perturbations.preempt_on.as_deref()
    }
    pub fn set_preempt_on(&mut self, value: Option<String>) {
        self.perturbations.preempt_on = value;
    }

    pub fn is_replayable(&self) -> bool {
        self.replayable.unwrap_or(true)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerConfig {
    pub run_id: String,
    pub run_dir: String,
    pub mode: String,
    pub strategy: StrategyKind,
    pub seed: u64,
    pub depth: u32,
    pub max_steps: u64,
    pub timeout_virtual_ns: u64,
    pub fork_from_step: Option<u64>,
    pub parent_schedule_path: Option<String>,
    pub parent_events_path: Option<String>,
    pub target: String,
    pub target_kind: String,
    pub preempt_on: String,
    pub debug: bool,
    pub unmanaged_block_ms: u64,
    #[serde(default)]
    pub detect_external_io: bool,
    #[serde(default)]
    pub fail_on_external_io: bool,
    #[serde(default)]
    pub fault_inject: Vec<String>,
    #[serde(default = "default_granularity")]
    pub granularity: String,
    #[serde(default = "default_virtual_cpus")]
    pub virtual_cpus: u32,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default = "default_locale")]
    pub locale: String,
    #[serde(default)]
    pub clock_chaos: bool,
    #[serde(default)]
    pub clock_epoch: Option<ClockEpoch>,
    #[serde(default)]
    pub clock_epoch_preset: Option<ClockEpoch>,
    #[serde(default)]
    pub listdir_shuffle: bool,
    #[serde(default)]
    pub hermetic_fs: bool,
    #[serde(default)]
    pub fail_on_unhermetic_fs: bool,
    #[serde(default)]
    pub scrub_env: bool,
    #[serde(default)]
    pub gc_chaos: bool,
    #[serde(default)]
    pub test_order_seed: Option<u64>,
    #[serde(default)]
    pub check_state_leak: bool,
    #[serde(default)]
    pub detect_subprocess: bool,
    #[serde(default)]
    pub detect_lock_cycles: bool,
    #[serde(default)]
    pub detect_races: bool,
    #[serde(default)]
    pub check_resource_leaks: bool,
    #[serde(default)]
    pub cancel_chaos: bool,
    #[serde(default)]
    pub seed_entropy: bool,
    #[serde(default)]
    pub spurious_wakeups: bool,
    #[serde(default)]
    pub stale_reads: bool,
    #[serde(default)]
    pub timeout_chaos: bool,
    #[serde(default)]
    pub interrupt_chaos: bool,
    #[serde(default)]
    pub collection_shuffle: bool,
    #[serde(default)]
    pub check_static_mutation: bool,
    #[serde(default)]
    pub detect_port_leaks: bool,
    #[serde(default)]
    pub detect_check_then_act: bool,
    #[serde(default)]
    pub detect_fragile_asserts: bool,
    #[serde(default)]
    pub shuffle_classpath: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_cost_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep_jitter_pct: Option<u32>,
    #[serde(default)]
    pub fail_on_unmanaged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmanaged_policy: Option<UnmanagedPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_descriptors: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_delay_max_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fault_specs: Vec<FaultRule>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub sql_row_shuffle: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detect_fs_case_mismatch: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub check_obstruction_freedom: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub tz_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub locale_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fs_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub dns_chaos: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub net_record: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub net_replay: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub propagate_children: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub port_isolation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_range_start: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_range_end: Option<u16>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pass_fast: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_concurrent_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_concurrent_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pct_horizon: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflict_sites: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forced_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forced_tid: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub record_branch_points: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turbo_prefix_until_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerResult {
    pub status: RunStatus,
    pub exit_code: i32,
    #[serde(default)]
    pub steps: u64,
    pub virtual_time_ns: u64,
    pub event_count: Option<u64>,
    pub event_hash: Option<String>,
    pub failure: Option<FailureInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_concurrent_step: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_concurrent_step: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub had_unmanaged: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub had_external_io: bool,
    #[serde(default = "default_some_true", skip_serializing_if = "is_none_or_true")]
    pub replayable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmanaged_threads_observed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmanaged_thread_names: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "target_entry")]
    pub target_entry: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "assertion_entry")]
    pub assertion_entry: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "causal_boundary_reached")]
    pub causal_boundary_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "valid_completion")]
    pub valid_completion: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "first_blocker")]
    pub first_blocker: Option<BlockerInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "fault_telemetry")]
    pub fault_telemetry: Option<FaultTelemetry>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "instrumentation_gaps"
    )]
    pub instrumentation_gaps: Option<InstrumentationGaps>,
}

/// One class the agent could not instrument (`kind == "uninstrumented"`) or instrumented at a
/// coarser granularity than requested (`kind == "degraded"`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstrumentationGap {
    #[serde(rename = "class")]
    pub class_name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub phase: String,
    #[serde(default, alias = "code_source")]
    pub code_source: String,
    #[serde(default)]
    pub application: bool,
}

impl InstrumentationGap {
    pub fn is_uninstrumented(&self) -> bool {
        self.kind.is_empty() || self.kind == "uninstrumented"
    }
}

/// Worker-side instrumentation coverage ledger: exact `count`, detailed `gaps` capped by the agent.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstrumentationGaps {
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub gaps: Vec<InstrumentationGap>,
}

impl WorkerResult {
    pub fn is_replayable(&self) -> bool {
        self.replayable.unwrap_or(true)
    }
}

/// Canonical classification of a Rewind run outcome separating valid product
/// results from infrastructure, instrumentation, harness, and target-discovery failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeClass {
    TargetPass,
    TargetFailure,
    InstrumentationAbort,
    EnvironmentFailure,
    HarnessError,
    TargetNotReached,
    /// The run hit `--max-steps` before finishing: censored search-limit data (a long or
    /// livelocked schedule), neither a pass nor a product failure.
    StepBudgetExhausted,
}

impl OutcomeClass {
    /// Canonical `snake_case` string name for this outcome class.
    pub fn as_str(self) -> &'static str {
        match self {
            OutcomeClass::TargetPass => "target_pass",
            OutcomeClass::TargetFailure => "target_failure",
            OutcomeClass::InstrumentationAbort => "instrumentation_abort",
            OutcomeClass::EnvironmentFailure => "environment_failure",
            OutcomeClass::HarnessError => "harness_error",
            OutcomeClass::TargetNotReached => "target_not_reached",
            OutcomeClass::StepBudgetExhausted => "step_budget_exhausted",
        }
    }

    /// Returns `true` iff this outcome represents a valid target execution (`TargetPass` or `TargetFailure`).
    pub fn is_valid_run(self) -> bool {
        matches!(self, OutcomeClass::TargetPass | OutcomeClass::TargetFailure)
    }
}

impl fmt::Display for OutcomeClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Aggregated counts of [`OutcomeClass`] across a set of runs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutcomeBreakdown {
    pub target_pass: usize,
    pub target_failure: usize,
    pub instrumentation_abort: usize,
    pub environment_failure: usize,
    pub harness_error: usize,
    pub target_not_reached: usize,
    /// Runs that hit `--max-steps` (censored; excluded from `valid_runs()`).
    #[serde(default)]
    pub step_budget_exhausted: usize,
}

impl OutcomeBreakdown {
    /// Increment the counter corresponding to `class`.
    pub fn add_outcome(&mut self, class: OutcomeClass) {
        match class {
            OutcomeClass::TargetPass => self.target_pass += 1,
            OutcomeClass::TargetFailure => self.target_failure += 1,
            OutcomeClass::InstrumentationAbort => self.instrumentation_abort += 1,
            OutcomeClass::EnvironmentFailure => self.environment_failure += 1,
            OutcomeClass::HarnessError => self.harness_error += 1,
            OutcomeClass::TargetNotReached => self.target_not_reached += 1,
            OutcomeClass::StepBudgetExhausted => self.step_budget_exhausted += 1,
        }
    }

    /// Classify every [`RunRecord`] in `records` into an aggregated [`OutcomeBreakdown`].
    pub fn from_records(records: &[RunRecord]) -> Self {
        let mut out = Self::default();
        for rec in records {
            out.add_outcome(classify_outcome(rec));
        }
        out
    }

    /// Number of valid target runs (`target_pass + target_failure`).
    pub fn valid_runs(&self) -> usize {
        self.target_pass + self.target_failure
    }

    /// Total number of runs across all outcome classes.
    pub fn total_runs(&self) -> usize {
        self.target_pass
            + self.target_failure
            + self.instrumentation_abort
            + self.environment_failure
            + self.harness_error
            + self.target_not_reached
            + self.step_budget_exhausted
    }

    /// Number of invalid/non-target runs (`total_runs() - valid_runs()`).
    pub fn invalid_runs(&self) -> usize {
        self.instrumentation_abort
            + self.environment_failure
            + self.harness_error
            + self.target_not_reached
            + self.step_budget_exhausted
    }

    /// Upper bound on failure probability at 95% confidence over `valid_runs()`,
    /// returning `None` if any target failure, harness error or step-budget exhaustion occurred
    /// (censored schedules may be exactly the failing ones), if `valid_runs() == 0`, or if
    /// `distinct_schedules <= 1`.
    pub fn confidence_bound_95(&self, distinct_schedules: usize) -> Option<f64> {
        if self.target_failure == 0
            && self.harness_error == 0
            && self.step_budget_exhausted == 0
            && self.valid_runs() > 0
            && distinct_schedules > 1
        {
            Some(crate::analysis::zero_failure_confidence_upper_bound(
                self.valid_runs(),
                0.95,
            )?)
        } else {
            None
        }
    }
}

pub(crate) fn looks_like_harness_bootstrap_failure(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "agent config parse",
        "failed to parse worker config",
        "invalid .worker_result.json",
        "protocol version mismatch",
        "protocol mismatch",
        "rewind_cli_protocol_version",
        "could not find or load main class dev.rewind.agent",
        "classnotfoundexception: dev.rewind.agent",
        "noclassdeffounderror: dev/rewind/agent",
        "error opening zip file or jar manifest missing",
        "agent library failed to init",
        "error occurred during initialization of vm",
        "no module named 'rewindpy'",
        "no module named \"rewindpy\"",
        "no module named 'pytest'",
        "no module named \"pytest\"",
        "missing agent jar",
        "agent jar not found",
        "failed to spawn worker",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

pub(crate) fn is_harness_error_failure(f: &FailureInfo) -> bool {
    let kind_lower = f.kind.to_ascii_lowercase();
    kind_lower.starts_with("harness_")
        || matches!(
            kind_lower.as_str(),
            "agent_bootstrap_error"
                | "missing_agent_jar"
                | "protocol_mismatch"
                | "config_error"
                | "launch_error"
        )
        || looks_like_harness_bootstrap_failure(&f.message)
}

/// Returns `true` iff `text` matches a JVM bytecode/instrumentation linkage corruption error
/// caused by agent instrumentation rather than a product-code bug.
pub fn looks_like_instrumentation_linkage_corruption(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("incompatibleclasschangeerror")
        || lower.contains("does not implement collection")
        || lower.contains("does not implement java.util.collection")
        || lower.contains("verifyerror")
        || lower.contains("classformaterror")
        || lower.contains("classcircularityerror")
        || lower.contains("illegal lookupclass")
    {
        return true;
    }
    if (lower.contains("nosuchmethoderror") || lower.contains("noclassdeffounderror"))
        && (lower.contains("dev.rewind.") || lower.contains("dev/rewind/"))
    {
        return true;
    }
    if lower.contains("abstractmethoderror")
        && (lower.contains("rewind")
            || lower.contains("dev.rewind.")
            || lower.contains("dev/rewind/"))
    {
        return true;
    }
    false
}

fn is_testng_failed_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    let Some(rest) = trimmed.strip_prefix("FAILED:") else {
        return false;
    };
    let rest = rest.trim_start();
    if rest.is_empty() {
        return false;
    }
    let first_token = rest.split_whitespace().next().unwrap_or("");
    if first_token.is_empty() {
        return false;
    }
    let rest_lower = rest.to_ascii_lowercase();
    let first_lower = first_token.to_ascii_lowercase();
    let has_test_sep = first_token.contains('.') || first_token.contains('#') || first_token.contains('(');
    if !has_test_sep
        && (matches!(
            first_lower.as_str(),
            "bootstrap" | "agent" | "harness" | "worker" | "setup" | "init"
        ) || (rest != first_token
            && ["bootstrap", "agent", "harness", "worker", "setup", "init"]
                .iter()
                .any(|w| rest_lower.contains(w))))
    {
        return false;
    }
    first_token.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '_' | '$' | '.' | '#' | '(' | ')' | ',' | '[' | ']')
    }) && first_token
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
}

/// Returns `true` iff `text` looks like a genuine test-framework assertion failure and does NOT
/// match an instrumentation linkage corruption error.
pub fn looks_like_test_framework_assertion_failure(text: &str) -> bool {
    if looks_like_instrumentation_linkage_corruption(text) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("assertionerror")
        || lower.contains("assertionfailederror")
        || lower.contains("comparisonfailure")
        || lower.contains("testfailedexception")
        || text.lines().any(is_testng_failed_line)
        || lower.contains("org.opentest4j.assertionfailederror")
        || lower.contains("org.testng.assert")
        || lower.contains("org.scalatest.exceptions.testfailedexception")
}

/// Returns the canonical name of the first active perturbation flag/option in `p`, if any.
pub fn detect_active_perturbation_kind(p: &PerturbationConfig) -> Option<String> {
    if p.timeout_chaos {
        return Some("timeout_chaos".to_string());
    }
    if p.queue_delay_max_ms.is_some_and(|ms| ms > 0) {
        return Some("queue_delay".to_string());
    }
    if p.spurious_wakeups {
        return Some("spurious_wakeups".to_string());
    }
    if p.clock_chaos || p.clock_epoch.is_some() {
        return Some("clock_chaos".to_string());
    }
    if p.sleep_jitter_pct.is_some_and(|pct| pct > 0) {
        return Some("sleep_jitter".to_string());
    }
    if p.interrupt_chaos {
        return Some("interrupt_chaos".to_string());
    }
    if p.cancel_chaos {
        return Some("cancel_chaos".to_string());
    }
    if p.stale_reads {
        return Some("stale_reads".to_string());
    }
    if p.gc_chaos {
        return Some("gc_chaos".to_string());
    }
    if !p.fault_specs.is_empty() {
        return Some("fault_spec".to_string());
    }
    None
}

/// Evaluates `expected_signature` against `record` and tags perturbation-induced failures.
pub fn tag_perturbation_and_signature(
    record: &mut RunRecord,
    expected_signature: Option<&ExpectedSignature>,
    explicit_perturbation_kind: Option<&str>,
) {
    if let Some(sig) = expected_signature.filter(|s| !s.is_empty()) {
        let matched = sig.matches_run(record);
        record.signature_matched = Some(matched);
        record.matched_signature = if matched { Some(sig.describe()) } else { None };
    }
    // A `--max-steps` budget stop is a search limit, never perturbation-induced.
    let budget_stop = record.status == RunStatus::Timeout
        && record
            .failure
            .as_ref()
            .is_some_and(is_step_budget_exhausted_failure);
    if !record.status.is_pass() && !budget_stop {
        let pert_kind = explicit_perturbation_kind
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| detect_active_perturbation_kind(&record.perturbations));
        if let Some(kind) = pert_kind {
            let timeout_or_pert_like = record.status == RunStatus::Timeout
                || record.failure.as_ref().is_some_and(|f| {
                    let kind_lower = f.kind.to_ascii_lowercase();
                    let msg_lower = f.message.to_ascii_lowercase();
                    matches!(
                        kind_lower.as_str(),
                        "timeout"
                            | "wall_timeout"
                            | "timing_margin"
                            | "perturbation"
                            | "sleep_sweep"
                    ) || msg_lower.contains("timeout")
                        || msg_lower.contains("timed out")
                        || msg_lower.contains("never woke up")
                });
            let sig_mismatch = expected_signature.is_some_and(|s| !s.is_empty())
                && record.signature_matched == Some(false);
            if timeout_or_pert_like || sig_mismatch {
                record.perturbation_induced = Some(true);
                record.perturbation_kind = Some(kind);
            }
        }
    }
}

fn is_assertion_failure_not_linkage_error(record: &RunRecord, f: &FailureInfo) -> bool {
    if record.status != RunStatus::Fail {
        return false;
    }
    if looks_like_instrumentation_linkage_corruption(&f.kind) {
        return false;
    }
    if record.first_blocker.as_ref().is_some_and(|b| {
        looks_like_instrumentation_linkage_corruption(&b.message)
            || b.exception_type
                .as_deref()
                .is_some_and(looks_like_instrumentation_linkage_corruption)
    }) {
        return false;
    }
    let kind_lower = f.kind.to_ascii_lowercase();
    let msg_lower = f.message.trim_start().to_ascii_lowercase();
    let kind_is_assertion = matches!(kind_lower.as_str(), "assertion_failure" | "assertion")
        || kind_lower.contains("assertionerror")
        || kind_lower.contains("assertionfailederror")
        || kind_lower.contains("comparisonfailure")
        || kind_lower.contains("testfailedexception");
    let msg_starts_with_assertion = [
        "assertionerror",
        "java.lang.assertionerror",
        "assertionfailederror",
        "org.opentest4j.assertionfailederror",
        "junit.framework.assertionfailederror",
        "comparisonfailure",
        "junit.framework.comparisonfailure",
        "org.junit.comparisonfailure",
        "testfailedexception",
        "org.scalatest.exceptions.testfailedexception",
    ]
    .iter()
    .any(|prefix| msg_lower.starts_with(prefix));

    if !kind_is_assertion && !msg_starts_with_assertion {
        return false;
    }

    let msg_starts_with_linkage = [
        "verifyerror",
        "java.lang.verifyerror",
        "incompatibleclasschangeerror",
        "java.lang.incompatibleclasschangeerror",
        "classformaterror",
        "java.lang.classformaterror",
        "classcircularityerror",
        "java.lang.classcircularityerror",
    ]
    .iter()
    .any(|prefix| msg_lower.starts_with(prefix));
    !msg_starts_with_linkage
}

fn is_instrumentation_abort_failure(record: &RunRecord, f: &FailureInfo) -> bool {
    if is_assertion_failure_not_linkage_error(record, f) {
        return false;
    }
    matches!(
        f.kind.to_ascii_lowercase().as_str(),
        "instrumentation_abort"
            | "agent_abort"
            | "scheduler_abort"
            | "unmanaged_error"
            | "unmanaged"
            | "divergence"
    ) || looks_like_instrumentation_linkage_corruption(&f.message)
        || looks_like_instrumentation_linkage_corruption(&f.kind)
}

fn record_has_instrumentation_linkage_corruption(record: &RunRecord) -> bool {
    if let Some(f) = record.failure.as_ref() {
        if !is_assertion_failure_not_linkage_error(record, f)
            && (looks_like_instrumentation_linkage_corruption(&f.message)
                || looks_like_instrumentation_linkage_corruption(&f.kind))
        {
            return true;
        }
    }
    if let Some(b) = record.first_blocker.as_ref() {
        if looks_like_instrumentation_linkage_corruption(&b.message)
            || b.exception_type
                .as_deref()
                .is_some_and(looks_like_instrumentation_linkage_corruption)
        {
            return true;
        }
    }
    false
}

fn is_environment_failure(record: &RunRecord) -> bool {
    if record.exit_code == 137 {
        return true;
    }
    let Some(f) = record.failure.as_ref() else {
        return false;
    };
    let kind_lower = f.kind.to_ascii_lowercase();
    if record.status == RunStatus::Timeout && kind_lower == "wall_timeout" {
        return true;
    }
    if kind_lower == "port_leak" {
        return false;
    }
    if matches!(
        kind_lower.as_str(),
        "environment_failure"
            | "bind_collision"
            | "infra"
            | "infrastructure"
            | "network_error"
            | "oom"
    ) {
        return true;
    }
    let combined = format!("{}: {}", f.kind, f.message);
    let matches = crate::log_signatures::classify_failure_signatures(
        &[("failure", &combined)],
        std::path::Path::new("."),
    );
    matches
        .iter()
        .any(|m| crate::log_signatures::is_environment_failure_signature(&m.id))
}

fn is_target_not_reached_failure(f: &FailureInfo) -> bool {
    const PHRASES: &[&str] = &[
        "no tests collected",
        "no_tests_collected",
        "0 tests collected",
        "0 tests executed",
        "no tests found",
    ];
    let kind_lower = f.kind.to_ascii_lowercase();
    if kind_lower.trim() == "target_not_reached" {
        return true;
    }
    let msg_lower = f.message.to_ascii_lowercase();
    PHRASES
        .iter()
        .any(|p| kind_lower.contains(p) || msg_lower.contains(p))
}

/// Failure kind the JVM worker emits when the target executed zero tests (abstract/interface
/// target, no discoverable tests, framework flag mismatch, missing method, or every test
/// skipped/disabled). Not a pass and not a product failure: classified as `TargetNotReached`.
pub const NO_TESTS_EXECUTED_KIND: &str = "no_tests_executed";

/// Returns `true` when `f` is the typed [`NO_TESTS_EXECUTED_KIND`] worker failure.
pub fn is_no_tests_executed_failure(f: &FailureInfo) -> bool {
    f.kind.trim().eq_ignore_ascii_case(NO_TESTS_EXECUTED_KIND)
}

/// User-facing line for runs in `records` that executed no tests, or `None` when none did.
pub fn no_tests_executed_guidance(records: &[RunRecord]) -> Option<String> {
    let msgs: Vec<&str> = records
        .iter()
        .filter_map(|r| r.failure.as_ref())
        .filter(|f| is_no_tests_executed_failure(f))
        .map(|f| f.message.as_str())
        .collect();
    let first = msgs.first()?;
    Some(format!("{} run(s) executed no tests: {first}", msgs.len()))
}

/// Failure kind the JVM and Python workers emit when a run exceeds `--max-steps`.
pub const STEP_BUDGET_EXHAUSTED_KIND: &str = "step_budget_exhausted";

/// Returns `true` when `f` is a `--max-steps` budget stop: the typed
/// [`STEP_BUDGET_EXHAUSTED_KIND`], or a legacy record (kind `timeout` / `max_steps` /
/// `max_steps_exceeded`) whose message is the workers' budget text
/// (`max_steps exceeded (N)` on the JVM, `Exceeded maxSteps (N)` in Python).
pub fn is_step_budget_exhausted_failure(f: &FailureInfo) -> bool {
    let kind = f.kind.trim().to_ascii_lowercase();
    if kind == STEP_BUDGET_EXHAUSTED_KIND {
        return true;
    }
    let msg = f.message.trim_start();
    matches!(kind.as_str(), "timeout" | "max_steps" | "max_steps_exceeded")
        && (msg.starts_with("max_steps exceeded") || msg.starts_with("Exceeded maxSteps"))
}

/// Classify a [`RunRecord`] into its canonical [`OutcomeClass`] using strict priority order:
/// 0. `InstrumentationAbort` (instrumentation linkage/bytecode corruption signals, before `HarnessError`)
/// 1. `HarnessError`
/// 2. `InstrumentationAbort` (explicit unmanaged/divergence/abort signals)
/// 3. `EnvironmentFailure` (exit 137, wall_timeout, infra/bind_collision signatures; excluding `port_leak`)
/// 4. `TargetNotReached` (`target_reached == Some(false)` or 0-tests-collected messages)
/// 5. `InstrumentationAbort` (remaining `RunStatus::Error`)
/// 6. `StepBudgetExhausted` (`RunStatus::Timeout` with a `--max-steps` budget stop)
/// 7. `TargetPass` (`RunStatus::Pass` that entered the target and completed validly), else
///    `TargetNotReached` (`target_entry == Some(false)` or `valid_completion == Some(false)`)
/// 8. `TargetFailure` (`Fail | Deadlock | Timeout`)
pub fn classify_outcome(record: &RunRecord) -> OutcomeClass {
    if record_has_instrumentation_linkage_corruption(record) {
        return OutcomeClass::InstrumentationAbort;
    }

    if record
        .failure
        .as_ref()
        .is_some_and(is_no_tests_executed_failure)
    {
        return OutcomeClass::TargetNotReached;
    }

    if record.status == RunStatus::HarnessError
        || ((record.status == RunStatus::Error || record.status == RunStatus::Pass)
            && record.failure.as_ref().is_some_and(is_harness_error_failure))
    {
        return OutcomeClass::HarnessError;
    }

    if record.status == RunStatus::UnmanagedError
        || record.status == RunStatus::Divergence
        || record
            .failure
            .as_ref()
            .is_some_and(|f| is_instrumentation_abort_failure(record, f))
    {
        return OutcomeClass::InstrumentationAbort;
    }

    if (!record.status.is_pass() || record.exit_code != 0 || record.failure.is_some())
        && is_environment_failure(record)
    {
        return OutcomeClass::EnvironmentFailure;
    }

    if record.target_reached == Some(false)
        || (matches!(record.status, RunStatus::Pass | RunStatus::Error)
            && (record.target_entry == Some(false) || record.valid_completion == Some(false)))
        || record
            .failure
            .as_ref()
            .is_some_and(is_target_not_reached_failure)
    {
        return OutcomeClass::TargetNotReached;
    }

    if record.status == RunStatus::Error {
        return OutcomeClass::InstrumentationAbort;
    }

    if record.status == RunStatus::Timeout
        && record
            .failure
            .as_ref()
            .is_some_and(is_step_budget_exhausted_failure)
    {
        return OutcomeClass::StepBudgetExhausted;
    }

    if record.status == RunStatus::Pass {
        if record.target_entry == Some(false) || record.valid_completion == Some(false) {
            return OutcomeClass::TargetNotReached;
        }
        if record.exit_code != 0 || record.failure.is_some() {
            return OutcomeClass::InstrumentationAbort;
        }
        return OutcomeClass::TargetPass;
    }

    OutcomeClass::TargetFailure
}

/// Evidence class of a run that counts as an observation about the target.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum EvidenceKind {
    Pass,
    Failure,
}

/// Why a run does not count as evidence about the target (see [`evidence_eligibility`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum EvidenceIneligible {
    /// `classify_outcome` is `InstrumentationAbort`.
    InstrumentationAbort,
    /// `classify_outcome` is `EnvironmentFailure`.
    EnvironmentFailure,
    /// `classify_outcome` is `HarnessError`.
    HarnessError,
    /// `classify_outcome` is `TargetNotReached`, or `target_reached == Some(false)`.
    TargetNotReached,
    /// `classify_outcome` is `StepBudgetExhausted` (censored search-limit stop).
    StepBudgetExhausted,
    /// `target_entry == Some(false)`.
    TargetNotEntered,
    /// `valid_completion == Some(false)` that is not a scheduler-abort echo.
    InvalidCompletion,
    /// A `first_blocker` that is not a scheduler-abort echo.
    SetupBlocker,
    /// `replayable == Some(false)`.
    NotReplayable,
    /// `unmanaged_threads_observed > 0`.
    UnmanagedThreads,
}

impl EvidenceIneligible {
    /// Stable `snake_case` reason code.
    pub fn as_str(self) -> &'static str {
        match self {
            EvidenceIneligible::InstrumentationAbort => "instrumentation_abort",
            EvidenceIneligible::EnvironmentFailure => "environment_failure",
            EvidenceIneligible::HarnessError => "harness_error",
            EvidenceIneligible::TargetNotReached => "target_not_reached",
            EvidenceIneligible::StepBudgetExhausted => "step_budget_exhausted",
            EvidenceIneligible::TargetNotEntered => "target_not_entered",
            EvidenceIneligible::InvalidCompletion => "invalid_completion",
            EvidenceIneligible::SetupBlocker => "setup_blocker",
            EvidenceIneligible::NotReplayable => "not_replayable",
            EvidenceIneligible::UnmanagedThreads => "unmanaged_threads",
        }
    }
}

impl fmt::Display for EvidenceIneligible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The one shared rule for "does this run count as evidence about the target": a passing
/// control, a failing twin, a confidence sample, a bisection endpoint. Checks, in order:
/// the outcome class must be `TargetPass` or `TargetFailure`; `target_reached` and
/// `target_entry` must not be `Some(false)`; a pass must have no `first_blocker` and must not
/// have `valid_completion == Some(false)`; a failure with a `first_blocker` or
/// `valid_completion == Some(false)` is only eligible when [`is_schedule_verdict_failure`]
/// identifies them as the scheduler-abort echo; `replayable` must not be `Some(false)`; and no
/// unmanaged thread may have been observed. Unknown (`None`) fields are not disqualifying.
pub fn evidence_eligibility(record: &RunRecord) -> Result<EvidenceKind, EvidenceIneligible> {
    let kind = match classify_outcome(record) {
        OutcomeClass::TargetPass => EvidenceKind::Pass,
        OutcomeClass::TargetFailure => EvidenceKind::Failure,
        OutcomeClass::InstrumentationAbort => return Err(EvidenceIneligible::InstrumentationAbort),
        OutcomeClass::EnvironmentFailure => return Err(EvidenceIneligible::EnvironmentFailure),
        OutcomeClass::HarnessError => return Err(EvidenceIneligible::HarnessError),
        OutcomeClass::TargetNotReached => return Err(EvidenceIneligible::TargetNotReached),
        OutcomeClass::StepBudgetExhausted => return Err(EvidenceIneligible::StepBudgetExhausted),
    };
    if kind == EvidenceKind::Pass && (record.exit_code != 0 || record.failure.is_some()) {
        return Err(EvidenceIneligible::InvalidCompletion);
    }
    if record.target_reached == Some(false) {
        return Err(EvidenceIneligible::TargetNotReached);
    }
    if record.target_entry == Some(false) {
        return Err(EvidenceIneligible::TargetNotEntered);
    }
    let abort_echo = kind == EvidenceKind::Failure && is_schedule_verdict_failure(record);
    if record.first_blocker.is_some() && !abort_echo {
        return Err(EvidenceIneligible::SetupBlocker);
    }
    if record.valid_completion == Some(false) && !abort_echo {
        return Err(EvidenceIneligible::InvalidCompletion);
    }
    if record.replayable == Some(false) {
        return Err(EvidenceIneligible::NotReplayable);
    }
    if record.unmanaged_threads_observed.unwrap_or(0) > 0 {
        return Err(EvidenceIneligible::UnmanagedThreads);
    }
    Ok(kind)
}

/// User-facing guidance for runs in `records` that exhausted the step budget, or `None` when
/// none did. Names the largest `--max-steps` among them and the first such run for `rewind where`.
pub fn step_budget_exhausted_guidance(records: &[RunRecord]) -> Option<String> {
    let exhausted: Vec<&RunRecord> = records
        .iter()
        .filter(|r| classify_outcome(r) == OutcomeClass::StepBudgetExhausted)
        .collect();
    let first = exhausted.first()?;
    let max_steps = exhausted.iter().map(|r| r.max_steps).max().unwrap_or(first.max_steps);
    Some(format!(
        "{} run(s) exhausted the step budget (--max-steps {max_steps}): not a pass and not a product failure; raise --max-steps, or investigate a livelock with `rewind inspect where {}`",
        exhausted.len(),
        first.run_id
    ))
}

/// Mirrors the agent's `@<hex>` scrubbing of `firstBlocker` text (`replaceAll("@[0-9a-fA-F]+", "@...")`).
fn scrub_identity_hashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '@' && chars.peek().is_some_and(|n| n.is_ascii_hexdigit()) {
            while chars.peek().is_some_and(|n| n.is_ascii_hexdigit()) {
                chars.next();
            }
            out.push_str("...");
        }
    }
    out
}

/// Returns `true` when `record` is a scheduler verdict failure inside the test target: a
/// scheduler-detected deadlock, or a scheduler virtual-clock timeout (never a wall-clock watchdog
/// kill), on a replayable run that entered the target and took `steps > 0`.
///
/// The JVM agent marks every scheduler abort `validCompletion=false` and echoes the abort into
/// `firstBlocker` (phase `target`, exception `RewindAbortError` or the abort kind, same message).
/// That echo is not a setup blocker: such runs are schedule-dependent target failures and must get
/// fork bisection, `schedule_step` localization and a counterfactual proof attempt. A genuine
/// earlier blocker (another phase, exception or message) still disqualifies the run.
///
/// A `--max-steps` budget stop is never a schedule verdict: it classifies as
/// [`OutcomeClass::StepBudgetExhausted`] (censored data), so this returns `false` for it.
pub fn is_schedule_verdict_failure(record: &RunRecord) -> bool {
    classify_outcome(record) == OutcomeClass::TargetFailure && is_in_target_scheduler_abort(record)
}

/// Returns `true` when `record` ended in a scheduler abort inside the target (deadlock,
/// virtual-time timeout, or `--max-steps` budget stop) whose `firstBlocker`, if any, is only the
/// agent's echo of that abort. Used by `rewind where` to localize such runs at a schedule step
/// instead of as a setup blocker; unlike [`is_schedule_verdict_failure`] it also accepts
/// step-budget exhaustion (a livelock is investigated at its schedule steps).
pub fn is_in_target_scheduler_abort(record: &RunRecord) -> bool {
    let failure = record.failure.as_ref();
    let kind = failure.map(|f| f.kind.trim().to_ascii_lowercase());
    let status_ok = match record.status {
        RunStatus::Deadlock => kind.as_deref().is_none_or(|k| k == "deadlock"),
        RunStatus::Timeout => {
            kind.as_deref().is_some_and(|k| {
                matches!(
                    k,
                    "timeout"
                        | "virtual_timeout"
                        | "max_steps"
                        | "max_steps_exceeded"
                        | STEP_BUDGET_EXHAUSTED_KIND
                )
            }) && failure.is_some_and(|f| !f.message.to_ascii_lowercase().contains("wall"))
        }
        _ => false,
    };
    if !status_ok
        || !record.is_replayable()
        || record.steps == 0
        || record.target_reached == Some(false)
        || record.target_entry == Some(false)
        || record.unmanaged_threads_observed.unwrap_or(0) > 0
        || !matches!(
            classify_outcome(record),
            OutcomeClass::TargetFailure | OutcomeClass::StepBudgetExhausted
        )
    {
        return false;
    }
    let Some(blocker) = record.first_blocker.as_ref() else {
        return true;
    };
    let Some(f) = failure else {
        return false;
    };
    if !blocker.phase.trim().eq_ignore_ascii_case("target") {
        return false;
    }
    let exception_is_abort_echo = blocker.exception_type.as_deref().is_none_or(|ex| {
        let ex = ex.trim();
        ex.is_empty()
            || ex == "RewindAbortError"
            || ex.ends_with(".RewindAbortError")
            || ex.eq_ignore_ascii_case(f.kind.trim())
    });
    exception_is_abort_echo
        && scrub_identity_hashes(blocker.message.trim()) == scrub_identity_hashes(f.message.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_io_event_roundtrip() {
        let ev = CanonicalEvent {
            step: 4,
            t: 1_000,
            tid: "T0".to_string(),
            kind: EventKind::ExternalIo,
            op: "socket.connect".to_string(),
            loc: "client.py:18".to_string(),
            res: "127.0.0.1:8080".to_string(),
            detail: "injected=net-latency".to_string(),
        };

        let json = serde_json::to_string(&ev).unwrap();
        assert!(json.contains("\"kind\":\"EXTERNAL_IO\""));
        let decoded: CanonicalEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, ev);
        assert_eq!(EventKind::ExternalIo.to_string(), "EXTERNAL_IO");
        assert_eq!(
            EventKind::from_str_name("external_io"),
            Some(EventKind::ExternalIo)
        );
        assert_eq!(
            EventKind::from_str_name("EXTERNAL_IO"),
            Some(EventKind::ExternalIo)
        );
    }

    #[test]
    fn run_record_v1_backward_compat_and_skip_serializing_defaults() {
        let v1_json = r#"{
            "formatVersion": 1,
            "runId": "abcd1234",
            "runtime": "python",
            "runtimeVersion": "3.12.0",
            "target": "tests/test_net.py::test_req",
            "command": ["python", "-m", "rewindpy.worker"],
            "inputsHash": "sha256:00",
            "strategy": "pct",
            "seed": 0,
            "depth": 3,
            "maxSteps": 1000,
            "timeoutVirtualNs": 30000000000,
            "parentRunId": null,
            "forkFromStep": null,
            "status": "pass",
            "exitCode": 0,
            "steps": 5,
            "virtualTimeNs": 0,
            "eventCount": 6,
            "eventHash": "sha256:11",
            "failure": null,
            "startedAtUtc": "2026-12-07T00:00:00Z",
            "durationMs": 10
        }"#;

        let rec: RunRecord = serde_json::from_str(v1_json).unwrap();
        assert!(!rec.detect_external_io);
        assert!(!rec.fail_on_external_io);
        assert!(rec.fault_inject.is_empty());
        assert_eq!(rec.granularity, "full");
        assert_eq!(rec.virtual_cpus, 4);
        assert_eq!(rec.timezone, "UTC");
        assert_eq!(rec.locale, "ROOT");
        assert_eq!(rec.replayable, Some(true));
        assert_eq!(rec.target_reached, None);
        assert_eq!(rec.target_name, None);
        assert!(rec.is_replayable());

        let reserialized = serde_json::to_string(&rec).unwrap();
        assert!(!reserialized.contains("detectExternalIo"));
        assert!(!reserialized.contains("failOnExternalIo"));
        assert!(!reserialized.contains("faultInject"));
        assert!(!reserialized.contains("granularity"));
        assert!(!reserialized.contains("replayable"));
        assert!(!reserialized.contains("targetReached"));
        assert!(!reserialized.contains("targetName"));
        assert!(reserialized.contains("\"virtualCpus\":4"));
        assert!(reserialized.contains("\"timezone\":\"UTC\""));
        assert!(reserialized.contains("\"locale\":\"ROOT\""));

        let mut rec_with_flags = rec;
        rec_with_flags.detect_external_io = true;
        rec_with_flags.fail_on_external_io = true;
        rec_with_flags.fault_inject = vec!["net-error".to_string(), "proc-latency".to_string()];
        rec_with_flags.replayable = Some(false);
        assert!(!rec_with_flags.is_replayable());

        let json_with_flags = serde_json::to_string(&rec_with_flags).unwrap();
        assert!(json_with_flags.contains("\"detectExternalIo\":true"));
        assert!(json_with_flags.contains("\"failOnExternalIo\":true"));
        assert!(json_with_flags.contains("\"faultInject\":[\"net-error\",\"proc-latency\"]"));
        assert!(json_with_flags.contains("\"replayable\":false"));

        let roundtrip: RunRecord = serde_json::from_str(&json_with_flags).unwrap();
        assert!(roundtrip.detect_external_io);
        assert!(roundtrip.fail_on_external_io);
        assert_eq!(roundtrip.replayable, Some(false));
        assert!(!roundtrip.is_replayable());
        assert_eq!(
            roundtrip.fault_inject,
            vec!["net-error".to_string(), "proc-latency".to_string()]
        );

        // Zero perturbation keys serialized when PerturbationConfig is default
        for key in [
            "clockChaos",
            "clockEpoch",
            "clockEpochMs",
            "listdirShuffle",
            "hermeticFs",
            "failOnUnhermeticFs",
            "scrubEnv",
            "gcChaos",
            "testOrderSeed",
            "checkStateLeak",
            "detectSubprocess",
            "detectLockCycles",
            "detectRaces",
            "checkResourceLeaks",
            "cancelChaos",
            "seedEntropy",
            "spuriousWakeups",
            "staleReads",
            "timeoutChaos",
            "interruptChaos",
            "collectionShuffle",
            "checkStaticMutation",
            "detectPortLeaks",
            "detectCheckThenAct",
            "detectFragileAsserts",
            "shuffleClasspath",
            "stepCostNs",
            "sleepJitterPct",
            "failOnUnmanaged",
            "unmanagedPolicy",
            "executorDescriptors",
            "queueDelayMaxMs",
            "faultSpecs",
        ] {
            assert!(
                !reserialized.contains(key),
                "unexpected default perturbation key {key} in {reserialized}"
            );
        }
    }

    #[test]
    fn run_record_perturbation_fields_roundtrip_exact_camel_case() {
        let v1_json = r#"{
            "formatVersion": 1,
            "runId": "abcd1234",
            "runtime": "python",
            "runtimeVersion": "3.12.0",
            "target": "tests/test_p.py::test_fn",
            "command": ["python", "-m", "rewindpy.worker"],
            "inputsHash": "sha256:00",
            "strategy": "pct",
            "seed": 0,
            "depth": 3,
            "maxSteps": 1000,
            "timeoutVirtualNs": 30000000000,
            "parentRunId": null,
            "forkFromStep": null,
            "status": "pass",
            "exitCode": 0,
            "steps": 5,
            "virtualTimeNs": 0,
            "eventCount": 6,
            "eventHash": "sha256:11",
            "failure": null,
            "startedAtUtc": "2026-12-07T00:00:00Z",
            "durationMs": 10
        }"#;
        let mut rec: RunRecord = serde_json::from_str(v1_json).unwrap();
        assert!(rec.perturbations.is_default());

        rec.perturbations = PerturbationConfig {
            clock_chaos: true,
            clock_epoch: Some(ClockEpoch::LeapDay),
            clock_epoch_ms: Some(1_750_000_000_123),
            listdir_shuffle: true,
            hermetic_fs: true,
            fail_on_unhermetic_fs: true,
            scrub_env: true,
            gc_chaos: true,
            test_order_seed: Some(99),
            check_state_leak: true,
            detect_subprocess: true,
            detect_lock_cycles: true,
            detect_races: true,
            check_resource_leaks: true,
            cancel_chaos: true,
            seed_entropy: true,
            spurious_wakeups: true,
            stale_reads: true,
            timeout_chaos: true,
            interrupt_chaos: true,
            collection_shuffle: true,
            check_static_mutation: true,
            detect_port_leaks: true,
            detect_check_then_act: true,
            detect_fragile_asserts: true,
            shuffle_classpath: true,
            step_cost_ns: Some(250_000),
            sleep_jitter_pct: Some(25),
            fail_on_unmanaged: true,
            unmanaged_policy: Some(UnmanagedPolicy::Adopt),
            executor_descriptors: Some("rewind-executors.json".to_string()),
            queue_delay_max_ms: Some(150),
            fault_specs: vec![crate::fault_spec::parse_inline_fault_rule(
                "http:api.example.com:/v1/orders:1=stream_reset",
            )
            .unwrap()],
            ..PerturbationConfig::default()
        };
        rec.set_preempt_on(Some("line".into()));
        rec.set_target_kind(Some("junit".into()));
        assert!(!rec.perturbations.is_default());

        let val: serde_json::Value = serde_json::to_value(&rec).unwrap();
        assert_eq!(val["preemptOn"], "line");
        assert_eq!(val["targetKind"], "junit");
        assert_eq!(val["clockChaos"], true);
        assert_eq!(val["clockEpoch"], "leap_day");
        assert_eq!(val["clockEpochMs"], 1_750_000_000_123i64);
        assert_eq!(val["listdirShuffle"], true);
        assert_eq!(val["hermeticFs"], true);
        assert_eq!(val["failOnUnhermeticFs"], true);
        assert_eq!(val["scrubEnv"], true);
        assert_eq!(val["gcChaos"], true);
        assert_eq!(val["testOrderSeed"], 99);
        assert_eq!(val["checkStateLeak"], true);
        assert_eq!(val["detectSubprocess"], true);
        assert_eq!(val["detectLockCycles"], true);
        assert_eq!(val["detectRaces"], true);
        assert_eq!(val["checkResourceLeaks"], true);
        assert_eq!(val["cancelChaos"], true);
        assert_eq!(val["seedEntropy"], true);
        assert_eq!(val["spuriousWakeups"], true);
        assert_eq!(val["staleReads"], true);
        assert_eq!(val["timeoutChaos"], true);
        assert_eq!(val["interruptChaos"], true);
        assert_eq!(val["collectionShuffle"], true);
        assert_eq!(val["checkStaticMutation"], true);
        assert_eq!(val["detectPortLeaks"], true);
        assert_eq!(val["detectCheckThenAct"], true);
        assert_eq!(val["detectFragileAsserts"], true);
        assert_eq!(val["shuffleClasspath"], true);
        assert_eq!(val["stepCostNs"], 250_000);
        assert_eq!(val["sleepJitterPct"], 25);
        assert_eq!(val["failOnUnmanaged"], true);
        assert_eq!(val["unmanagedPolicy"], "adopt");
        assert_eq!(val["executorDescriptors"], "rewind-executors.json");
        assert_eq!(val["queueDelayMaxMs"], 150);
        assert_eq!(
            val["faultSpecs"],
            serde_json::json!([{
                "boundary": "http",
                "authority": "api.example.com",
                "pathOrMethod": "/v1/orders",
                "nthCall": 1,
                "action": { "kind": "stream_reset" }
            }])
        );

        let decoded: RunRecord = serde_json::from_value(val).unwrap();
        assert_eq!(decoded.perturbations, rec.perturbations);
        assert_eq!(UnmanagedPolicy::from_str_name("ADOPT"), Some(UnmanagedPolicy::Adopt));
        assert_eq!(UnmanagedPolicy::from_str_name("ignore"), Some(UnmanagedPolicy::Ignore));
        assert_eq!(UnmanagedPolicy::from_str_name("fail"), Some(UnmanagedPolicy::Fail));
        assert_eq!(UnmanagedPolicy::Fail.to_string(), "fail");
        assert_eq!(ClockEpoch::from_str_name("leap-day"), Some(ClockEpoch::LeapDay));
        assert_eq!(ClockEpoch::from_str_name("leap_day"), Some(ClockEpoch::LeapDay));
        assert_eq!(ClockEpoch::Y2038.to_string(), "y2038");

        let preset_alias: PerturbationConfig =
            serde_json::from_str(r#"{"clockEpochPreset":"midnight"}"#).unwrap();
        assert_eq!(preset_alias.clock_epoch, Some(ClockEpoch::Midnight));
    }

    #[test]
    fn worker_config_v1_backward_compat() {
        let v1_cfg = r#"{
            "runId": "abcd1234",
            "runDir": "/tmp/runs/abcd1234",
            "mode": "run",
            "strategy": "pct",
            "seed": 0,
            "depth": 3,
            "maxSteps": 1000,
            "timeoutVirtualNs": 30000000000,
            "forkFromStep": null,
            "parentSchedulePath": null,
            "parentEventsPath": null,
            "target": "t",
            "targetKind": "pytest",
            "preemptOn": "line",
            "debug": false,
            "unmanagedBlockMs": 2000
        }"#;

        let mut cfg: WorkerConfig = serde_json::from_str(v1_cfg).unwrap();
        assert!(!cfg.detect_external_io);
        assert!(!cfg.fail_on_external_io);
        assert!(cfg.fault_inject.is_empty());
        assert_eq!(cfg.granularity, "full");
        assert_eq!(cfg.virtual_cpus, 4);
        assert_eq!(cfg.timezone, "UTC");
        assert_eq!(cfg.locale, "ROOT");
        assert!(!cfg.clock_chaos);
        assert_eq!(cfg.clock_epoch, None);
        assert_eq!(cfg.clock_epoch_preset, None);
        assert!(!cfg.listdir_shuffle);
        assert!(!cfg.hermetic_fs);
        assert!(!cfg.fail_on_unhermetic_fs);
        assert!(!cfg.scrub_env);
        assert!(!cfg.gc_chaos);
        assert_eq!(cfg.test_order_seed, None);
        assert!(!cfg.check_state_leak);
        assert!(!cfg.detect_subprocess);
        assert!(!cfg.detect_lock_cycles);
        assert!(!cfg.detect_races);
        assert!(!cfg.check_resource_leaks);
        assert!(!cfg.cancel_chaos);
        assert!(!cfg.seed_entropy);
        assert!(!cfg.spurious_wakeups);
        assert!(!cfg.stale_reads);
        assert!(!cfg.timeout_chaos);
        assert!(!cfg.interrupt_chaos);
        assert!(!cfg.collection_shuffle);
        assert!(!cfg.check_static_mutation);
        assert!(!cfg.detect_port_leaks);
        assert!(!cfg.detect_check_then_act);
        assert!(!cfg.detect_fragile_asserts);
        assert!(!cfg.shuffle_classpath);
        assert_eq!(cfg.step_cost_ns, None);
        assert_eq!(cfg.sleep_jitter_pct, None);
        assert!(!cfg.fail_on_unmanaged);
        assert_eq!(cfg.unmanaged_policy, None);
        assert_eq!(cfg.executor_descriptors, None);
        assert_eq!(cfg.queue_delay_max_ms, None);
        assert!(cfg.fault_specs.is_empty());
        assert!(!cfg.port_isolation);
        assert_eq!(cfg.port_range_start, None);
        assert_eq!(cfg.port_range_end, None);
        assert!(!cfg.pass_fast);
        assert_eq!(cfg.first_concurrent_step, None);
        assert_eq!(cfg.last_concurrent_step, None);
        assert_eq!(cfg.pct_horizon, None);
        assert!(cfg.conflict_sites.is_empty());
        assert_eq!(cfg.forced_step, None);
        assert_eq!(cfg.forced_tid, None);
        assert!(!cfg.record_branch_points);

        let default_json = serde_json::to_string(&cfg).unwrap();
        assert!(!default_json.contains("stepCostNs"));
        assert!(!default_json.contains("sleepJitterPct"));
        assert!(!default_json.contains("unmanagedPolicy"));
        assert!(!default_json.contains("executorDescriptors"));
        assert!(!default_json.contains("queueDelayMaxMs"));
        assert!(!default_json.contains("faultSpecs"));
        assert!(!default_json.contains("portIsolation"));
        assert!(!default_json.contains("portRangeStart"));
        assert!(!default_json.contains("portRangeEnd"));
        assert!(!default_json.contains("passFast"));
        assert!(!default_json.contains("firstConcurrentStep"));
        assert!(!default_json.contains("lastConcurrentStep"));
        assert!(!default_json.contains("pctHorizon"));
        assert!(!default_json.contains("conflictSites"));
        assert!(!default_json.contains("forcedStep"));
        assert!(!default_json.contains("forcedTid"));
        assert!(!default_json.contains("recordBranchPoints"));

        cfg.clock_chaos = true;
        cfg.clock_epoch = Some(ClockEpoch::Dst);
        cfg.clock_epoch_preset = Some(ClockEpoch::Dst);
        cfg.test_order_seed = Some(7);
        cfg.detect_lock_cycles = true;
        cfg.detect_races = true;
        cfg.check_resource_leaks = true;
        cfg.cancel_chaos = true;
        cfg.seed_entropy = true;
        cfg.spurious_wakeups = true;
        cfg.stale_reads = true;
        cfg.timeout_chaos = true;
        cfg.interrupt_chaos = true;
        cfg.collection_shuffle = true;
        cfg.check_static_mutation = true;
        cfg.detect_port_leaks = true;
        cfg.detect_check_then_act = true;
        cfg.detect_fragile_asserts = true;
        cfg.shuffle_classpath = true;
        cfg.step_cost_ns = Some(500_000);
        cfg.sleep_jitter_pct = Some(15);
        cfg.fail_on_unmanaged = true;
        cfg.unmanaged_policy = Some(UnmanagedPolicy::Ignore);
        cfg.executor_descriptors = Some("executors.json".to_string());
        cfg.queue_delay_max_ms = Some(75);
        cfg.fault_specs = vec![crate::fault_spec::parse_inline_fault_rule(
            "grpc:pkg.Service:Call:1=status_code:UNAVAILABLE",
        )
        .unwrap()];
        cfg.port_isolation = true;
        cfg.port_range_start = Some(20000);
        cfg.port_range_end = Some(29999);
        cfg.pass_fast = true;
        cfg.first_concurrent_step = Some(10);
        cfg.last_concurrent_step = Some(42);
        cfg.pct_horizon = Some(64);
        cfg.conflict_sites = vec!["L1".to_string(), "app.py:12".to_string()];
        cfg.forced_step = Some(14);
        cfg.forced_tid = Some(1);
        cfg.record_branch_points = true;
        let val: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        assert_eq!(val["clockChaos"], true);
        assert_eq!(val["clockEpoch"], "dst");
        assert_eq!(val["clockEpochPreset"], "dst");
        assert_eq!(val["listdirShuffle"], false);
        assert_eq!(val["hermeticFs"], false);
        assert_eq!(val["failOnUnhermeticFs"], false);
        assert_eq!(val["scrubEnv"], false);
        assert_eq!(val["gcChaos"], false);
        assert_eq!(val["testOrderSeed"], 7);
        assert_eq!(val["checkStateLeak"], false);
        assert_eq!(val["detectSubprocess"], false);
        assert_eq!(val["detectLockCycles"], true);
        assert_eq!(val["detectRaces"], true);
        assert_eq!(val["checkResourceLeaks"], true);
        assert_eq!(val["cancelChaos"], true);
        assert_eq!(val["seedEntropy"], true);
        assert_eq!(val["spuriousWakeups"], true);
        assert_eq!(val["staleReads"], true);
        assert_eq!(val["timeoutChaos"], true);
        assert_eq!(val["interruptChaos"], true);
        assert_eq!(val["collectionShuffle"], true);
        assert_eq!(val["checkStaticMutation"], true);
        assert_eq!(val["detectPortLeaks"], true);
        assert_eq!(val["detectCheckThenAct"], true);
        assert_eq!(val["detectFragileAsserts"], true);
        assert_eq!(val["shuffleClasspath"], true);
        assert_eq!(val["stepCostNs"], 500_000);
        assert_eq!(val["sleepJitterPct"], 15);
        assert_eq!(val["failOnUnmanaged"], true);
        assert_eq!(val["unmanagedPolicy"], "ignore");
        assert_eq!(val["executorDescriptors"], "executors.json");
        assert_eq!(val["queueDelayMaxMs"], 75);
        assert_eq!(
            val["faultSpecs"],
            serde_json::json!([{
                "boundary": "grpc",
                "authority": "pkg.Service",
                "pathOrMethod": "Call",
                "nthCall": 1,
                "action": { "kind": "status_code", "code": "UNAVAILABLE" }
            }])
        );
        assert_eq!(val["portIsolation"], true);
        assert_eq!(val["portRangeStart"], 20000);
        assert_eq!(val["portRangeEnd"], 29999);
        assert_eq!(val["passFast"], true);
        assert_eq!(val["firstConcurrentStep"], 10);
        assert_eq!(val["lastConcurrentStep"], 42);
        assert_eq!(val["pctHorizon"], 64);
        assert_eq!(val["conflictSites"], serde_json::json!(["L1", "app.py:12"]));
        assert_eq!(val["forcedStep"], 14);
        assert_eq!(val["forcedTid"], 1);
        assert_eq!(val["recordBranchPoints"], true);

        let decoded: WorkerConfig = serde_json::from_value(val).unwrap();
        assert_eq!(decoded.forced_step, Some(14));
        assert_eq!(decoded.forced_tid, Some(1));
        assert!(decoded.record_branch_points);
        assert_eq!(decoded.pct_horizon, Some(64));
        assert_eq!(
            decoded.conflict_sites,
            vec!["L1".to_string(), "app.py:12".to_string()]
        );
        assert!(decoded.detect_lock_cycles);
        assert!(decoded.detect_races);
        assert!(decoded.check_resource_leaks);
        assert!(decoded.cancel_chaos);
        assert!(decoded.seed_entropy);
        assert!(decoded.spurious_wakeups);
        assert!(decoded.stale_reads);
        assert!(decoded.timeout_chaos);
        assert!(decoded.interrupt_chaos);
        assert!(decoded.collection_shuffle);
        assert!(decoded.check_static_mutation);
        assert!(decoded.detect_port_leaks);
        assert!(decoded.detect_check_then_act);
        assert!(decoded.detect_fragile_asserts);
        assert!(decoded.shuffle_classpath);
        assert_eq!(decoded.step_cost_ns, Some(500_000));
        assert_eq!(decoded.sleep_jitter_pct, Some(15));
        assert!(decoded.fail_on_unmanaged);
        assert_eq!(decoded.unmanaged_policy, Some(UnmanagedPolicy::Ignore));
        assert_eq!(
            decoded.executor_descriptors.as_deref(),
            Some("executors.json")
        );
        assert_eq!(decoded.queue_delay_max_ms, Some(75));
        assert_eq!(decoded.fault_specs.len(), 1);
        assert!(decoded.port_isolation);
        assert_eq!(decoded.port_range_start, Some(20000));
        assert_eq!(decoded.port_range_end, Some(29999));
        assert!(decoded.pass_fast);
        assert_eq!(decoded.first_concurrent_step, Some(10));
        assert_eq!(decoded.last_concurrent_step, Some(42));
    }

    #[test]
    fn worker_result_v1_backward_compat_and_new_fields() {
        let v1_result = r#"{
            "status": "pass",
            "exitCode": 0,
            "steps": 12,
            "virtualTimeNs": 5000,
            "eventCount": 14,
            "eventHash": "sha256:abcd",
            "failure": null
        }"#;

        let mut res: WorkerResult = serde_json::from_str(v1_result).unwrap();
        assert_eq!(res.status, RunStatus::Pass);
        assert_eq!(res.first_concurrent_step, None);
        assert_eq!(res.last_concurrent_step, None);
        assert!(!res.had_unmanaged);
        assert!(!res.had_external_io);
        assert_eq!(res.replayable, Some(true));
        assert_eq!(res.target_reached, None);
        assert_eq!(res.target_name, None);
        assert!(res.is_replayable());

        let default_json = serde_json::to_string(&res).unwrap();
        for omitted in [
            "firstConcurrentStep",
            "lastConcurrentStep",
            "hadUnmanaged",
            "hadExternalIo",
            "replayable",
            "targetReached",
            "targetName",
        ] {
            assert!(
                !default_json.contains(omitted),
                "unexpected default key {omitted} in {default_json}"
            );
        }

        res.first_concurrent_step = Some(3);
        res.last_concurrent_step = Some(11);
        res.had_unmanaged = true;
        res.had_external_io = true;
        res.replayable = Some(false);
        res.target_reached = Some(true);
        res.target_name = Some("tests/test_p.py::test_fn".to_string());
        assert!(!res.is_replayable());

        let val = serde_json::to_value(&res).unwrap();
        assert_eq!(val["firstConcurrentStep"], 3);
        assert_eq!(val["lastConcurrentStep"], 11);
        assert_eq!(val["hadUnmanaged"], true);
        assert_eq!(val["hadExternalIo"], true);
        assert_eq!(val["replayable"], false);
        assert_eq!(val["targetReached"], true);
        assert_eq!(val["targetName"], "tests/test_p.py::test_fn");

        let roundtrip: WorkerResult = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip.first_concurrent_step, Some(3));
        assert_eq!(roundtrip.last_concurrent_step, Some(11));
        assert!(roundtrip.had_unmanaged);
        assert!(roundtrip.had_external_io);
        assert_eq!(roundtrip.replayable, Some(false));
        assert_eq!(roundtrip.target_reached, Some(true));
        assert_eq!(
            roundtrip.target_name.as_deref(),
            Some("tests/test_p.py::test_fn")
        );
        assert!(!roundtrip.is_replayable());
    }

    #[test]
    fn strategy_kind_serde_and_display_roundtrip() {
        let cases = [
            (StrategyKind::Pct, "pct"),
            (StrategyKind::Random, "random"),
            (StrategyKind::Wakeup, "wakeup"),
            (StrategyKind::PctSync, "pct-sync"),
            (StrategyKind::Conflict, "conflict"),
            (StrategyKind::Starve, "starve"),
            (StrategyKind::Exhaustive, "exhaustive"),
            (StrategyKind::Guided, "guided"),
            (StrategyKind::Replay, "replay"),
            (StrategyKind::Fork, "fork"),
        ];
        for (kind, wire) in cases {
            assert_eq!(kind.to_string(), wire);
            let encoded = serde_json::to_string(&kind).unwrap();
            assert_eq!(encoded, format!("\"{wire}\""));
            let decoded: StrategyKind = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, kind);
        }
        let alias: StrategyKind = serde_json::from_str("\"pct_sync\"").unwrap();
        assert_eq!(alias, StrategyKind::PctSync);
    }

    #[test]
    fn run_status_harness_error_helpers_and_serde() {
        let status = RunStatus::HarnessError;
        assert!(!status.is_pass());
        assert!(status.is_harness_error());
        assert!(!status.is_test_failure());
        assert_eq!(status.to_string(), "harness_error");
        assert_eq!(
            RunStatus::from_str_name("harness_error"),
            Some(RunStatus::HarnessError)
        );
        assert_eq!(
            RunStatus::from_str_name("harness-error"),
            Some(RunStatus::HarnessError)
        );
        assert_eq!(
            RunStatus::from_str_name("HARNESS_ERROR"),
            Some(RunStatus::HarnessError)
        );

        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, "\"harness_error\"");
        let decoded: RunStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, RunStatus::HarnessError);

        assert!(RunStatus::Fail.is_test_failure());
        assert!(RunStatus::Deadlock.is_test_failure());
        assert!(RunStatus::Timeout.is_test_failure());
        assert!(!RunStatus::Error.is_test_failure());
        assert!(!RunStatus::Divergence.is_test_failure());
        assert!(!RunStatus::UnmanagedError.is_test_failure());
        assert!(!RunStatus::HarnessError.is_test_failure());
        assert!(!RunStatus::Pass.is_test_failure());
    }

    fn base_test_record(status: RunStatus) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: "r1".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "Suite#test".to_string(),
            command: vec!["java".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps: 5,
            virtual_time_ns: 10,
            event_count: 5,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-01-01T00:00:00Z".to_string(),
            duration_ms: 2,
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

    fn make_failure(kind: &str, message: &str) -> FailureInfo {
        FailureInfo {
            kind: kind.to_string(),
            message: message.to_string(),
            step: Some(1),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        }
    }

    #[test]
    fn classify_outcome_covers_all_six_variants_and_port_leak_vs_bind_collision() {
        // 1. TargetPass
        let pass_rec = base_test_record(RunStatus::Pass);
        assert_eq!(classify_outcome(&pass_rec), OutcomeClass::TargetPass);
        assert!(OutcomeClass::TargetPass.is_valid_run());

        // 2. TargetFailure (Fail / Deadlock / Timeout without wall_timeout)
        let mut fail_rec = base_test_record(RunStatus::Fail);
        fail_rec.failure = Some(make_failure("assertion", "expected 1 got 2"));
        assert_eq!(classify_outcome(&fail_rec), OutcomeClass::TargetFailure);
        assert!(OutcomeClass::TargetFailure.is_valid_run());

        let mut stat_fail_rec = base_test_record(RunStatus::Fail);
        stat_fail_rec.failure = Some(make_failure(
            "exception",
            "AssertionError: p-value 0.002 < 0.01",
        ));
        assert_eq!(classify_outcome(&stat_fail_rec), OutcomeClass::TargetFailure);

        let deadlock_rec = base_test_record(RunStatus::Deadlock);
        assert_eq!(classify_outcome(&deadlock_rec), OutcomeClass::TargetFailure);

        let mut vtimeout_rec = base_test_record(RunStatus::Timeout);
        vtimeout_rec.failure = Some(make_failure("virtual_timeout", "virtual time exceeded"));
        assert_eq!(classify_outcome(&vtimeout_rec), OutcomeClass::TargetFailure);

        // port_leak MUST remain TargetFailure even if message mentions BindException / Address already in use
        let mut port_leak_rec = base_test_record(RunStatus::Fail);
        port_leak_rec.failure = Some(make_failure(
            "port_leak",
            "java.net.BindException: Address already in use leaked by test",
        ));
        assert_eq!(classify_outcome(&port_leak_rec), OutcomeClass::TargetFailure);

        // BindException without port_leak kind MUST classify as EnvironmentFailure
        let mut bind_rec = base_test_record(RunStatus::Fail);
        bind_rec.failure = Some(make_failure(
            "exception",
            "java.net.BindException: Address already in use",
        ));
        assert_eq!(classify_outcome(&bind_rec), OutcomeClass::EnvironmentFailure);

        // 3. EnvironmentFailure (exit 137, wall_timeout, infra failure kinds)
        let mut exit137_rec = base_test_record(RunStatus::Error);
        exit137_rec.exit_code = 137;
        assert_eq!(
            classify_outcome(&exit137_rec),
            OutcomeClass::EnvironmentFailure
        );

        let mut wall_to_rec = base_test_record(RunStatus::Timeout);
        wall_to_rec.failure = Some(make_failure("wall_timeout", "exceeded 120000ms"));
        assert_eq!(
            classify_outcome(&wall_to_rec),
            OutcomeClass::EnvironmentFailure
        );

        // 4. InstrumentationAbort (UnmanagedError, Divergence, non-harness Error, abort kinds)
        let unm_rec = base_test_record(RunStatus::UnmanagedError);
        assert_eq!(
            classify_outcome(&unm_rec),
            OutcomeClass::InstrumentationAbort
        );
        let div_rec = base_test_record(RunStatus::Divergence);
        assert_eq!(
            classify_outcome(&div_rec),
            OutcomeClass::InstrumentationAbort
        );
        let err_rec = base_test_record(RunStatus::Error);
        assert_eq!(
            classify_outcome(&err_rec),
            OutcomeClass::InstrumentationAbort
        );

        // 5. HarnessError (HarnessError status or Error with harness/bootstrap failure)
        let harness_rec = base_test_record(RunStatus::HarnessError);
        assert_eq!(classify_outcome(&harness_rec), OutcomeClass::HarnessError);

        let mut err_harness_rec = base_test_record(RunStatus::Error);
        err_harness_rec.failure = Some(make_failure("missing_agent_jar", "agent jar missing"));
        assert_eq!(
            classify_outcome(&err_harness_rec),
            OutcomeClass::HarnessError
        );

        let mut err_bootstrap_msg = base_test_record(RunStatus::Error);
        err_bootstrap_msg.failure = Some(make_failure("bootstrap", "No module named 'rewindpy'"));
        assert_eq!(
            classify_outcome(&err_bootstrap_msg),
            OutcomeClass::HarnessError
        );

        // 6. TargetNotReached (target_reached == Some(false) even with Pass, or 0 tests collected)
        let mut not_reached_pass = base_test_record(RunStatus::Pass);
        not_reached_pass.target_reached = Some(false);
        assert_eq!(
            classify_outcome(&not_reached_pass),
            OutcomeClass::TargetNotReached
        );

        let mut no_tests_err = base_test_record(RunStatus::Fail);
        no_tests_err.failure = Some(make_failure("pytest", "0 tests collected"));
        assert_eq!(
            classify_outcome(&no_tests_err),
            OutcomeClass::TargetNotReached
        );

        // F-FRAME-11: typed JVM zero-test outcome is never a pass and never a product failure,
        // whatever status/target_reached the worker reported.
        for status in [RunStatus::Error, RunStatus::Fail, RunStatus::Pass] {
            let mut no_tests = base_test_record(status);
            no_tests.target_reached = Some(true);
            no_tests.failure = Some(make_failure(
                NO_TESTS_EXECUTED_KIND,
                "No tests were executed for target a.AbstractFooTest: a.AbstractFooTest is an abstract class and cannot be run; target a concrete subclass",
            ));
            assert_eq!(classify_outcome(&no_tests), OutcomeClass::TargetNotReached);
            let mut bd = OutcomeBreakdown::default();
            bd.add_outcome(classify_outcome(&no_tests));
            assert_eq!(bd.valid_runs(), 0);
            assert_eq!(bd.target_failure, 0);
            let line = no_tests_executed_guidance(std::slice::from_ref(&no_tests)).unwrap();
            assert!(line.starts_with("1 run(s) executed no tests: No tests were executed for target a.AbstractFooTest"), "{line}");
        }
        assert!(no_tests_executed_guidance(std::slice::from_ref(&no_tests_err)).is_none());

        for invalid in [
            OutcomeClass::InstrumentationAbort,
            OutcomeClass::EnvironmentFailure,
            OutcomeClass::HarnessError,
            OutcomeClass::TargetNotReached,
        ] {
            assert!(!invalid.is_valid_run());
        }
    }

    fn abort_echo_blocker(exception_type: &str, message: &str) -> BlockerInfo {
        BlockerInfo {
            phase: "target".to_string(),
            class_name: Some("Suite#test".to_string()),
            exception_type: Some(exception_type.to_string()),
            message: message.to_string(),
            stack_top: None,
        }
    }

    #[test]
    fn schedule_verdict_failure_accepts_deadlock_and_scheduler_timeouts_with_abort_echo() {
        let msg = "deadlock detected: T1 (holds [lock:1], waits for lock:2) -> T2 (holds [lock:2], waits for lock:1)";
        let mut dl = base_test_record(RunStatus::Deadlock);
        dl.failure = Some(make_failure("deadlock", msg));
        dl.target_reached = Some(true);
        dl.target_entry = Some(true);
        dl.valid_completion = Some(false);
        assert!(is_schedule_verdict_failure(&dl), "no blocker at all");
        dl.first_blocker = Some(abort_echo_blocker("dev.rewind.rt.RewindAbortError", msg));
        assert!(is_schedule_verdict_failure(&dl), "RewindAbortError echo");
        dl.first_blocker = Some(abort_echo_blocker("deadlock", msg));
        assert!(is_schedule_verdict_failure(&dl), "recordFirstBlockerFromAbortLocked echo");
        // Outcome counting is unchanged.
        assert_eq!(classify_outcome(&dl), OutcomeClass::TargetFailure);

        // Agent scrubs identity hashes in firstBlocker text only.
        let mut hashed = base_test_record(RunStatus::Deadlock);
        hashed.failure = Some(make_failure("deadlock", "deadlock on Object@1a2b3c"));
        hashed.first_blocker =
            Some(abort_echo_blocker("dev.rewind.rt.RewindAbortError", "deadlock on Object@..."));
        assert!(is_schedule_verdict_failure(&hashed));

        for (kind, m) in [
            ("timeout", "virtual timeout exceeded (1000ns)"),
            ("virtual_timeout", "virtual time exceeded"),
        ] {
            let mut to = base_test_record(RunStatus::Timeout);
            to.failure = Some(make_failure(kind, m));
            to.valid_completion = Some(false);
            to.first_blocker = Some(abort_echo_blocker("dev.rewind.rt.RewindAbortError", m));
            assert!(is_schedule_verdict_failure(&to), "{kind}: {m}");
        }
    }

    #[test]
    fn schedule_verdict_failure_rejects_genuine_blockers_wall_timeouts_and_non_replayable() {
        let msg = "deadlock detected: T1 -> T2";
        let mk = || {
            let mut r = base_test_record(RunStatus::Deadlock);
            r.failure = Some(make_failure("deadlock", msg));
            r.valid_completion = Some(false);
            r.first_blocker = Some(abort_echo_blocker("dev.rewind.rt.RewindAbortError", msg));
            r
        };
        assert!(is_schedule_verdict_failure(&mk()));

        let mut setup = mk();
        setup.first_blocker.as_mut().unwrap().phase = "setup".to_string();
        assert!(!is_schedule_verdict_failure(&setup), "setup-phase blocker");

        let mut other = mk();
        other.first_blocker = Some(abort_echo_blocker("java.net.BindException", msg));
        assert!(!is_schedule_verdict_failure(&other), "different exception");

        let mut other_msg = mk();
        other_msg.first_blocker.as_mut().unwrap().message = "earlier abort".to_string();
        assert!(!is_schedule_verdict_failure(&other_msg), "different message");

        let mut non_replayable = mk();
        non_replayable.replayable = Some(false);
        assert!(!is_schedule_verdict_failure(&non_replayable));

        let mut unmanaged = mk();
        unmanaged.unmanaged_threads_observed = Some(1);
        assert!(!is_schedule_verdict_failure(&unmanaged));

        let mut not_reached = mk();
        not_reached.target_reached = Some(false);
        assert!(!is_schedule_verdict_failure(&not_reached));

        let mut zero_steps = mk();
        zero_steps.steps = 0;
        assert!(!is_schedule_verdict_failure(&zero_steps));

        let mut wall = base_test_record(RunStatus::Timeout);
        wall.failure = Some(make_failure("wall_timeout", "exceeded 120000ms"));
        assert!(!is_schedule_verdict_failure(&wall));

        let mut fail = base_test_record(RunStatus::Fail);
        fail.failure = Some(make_failure("assertion", "expected 1 got 2"));
        assert!(!is_schedule_verdict_failure(&fail), "plain assertion is not a scheduler verdict");
    }

    #[test]
    fn step_budget_exhausted_is_not_a_target_failure() {
        // Typed kind plus the legacy JVM / Python shapes (kind `timeout`, budget message).
        for (kind, msg) in [
            ("timeout", "max_steps exceeded (100)"),
            ("timeout", "Exceeded maxSteps (100)"),
            ("max_steps", "max_steps exceeded (100)"),
            ("step_budget_exhausted", "max_steps exceeded (100)"),
        ] {
            let mut rec = base_test_record(RunStatus::Timeout);
            rec.failure = Some(make_failure(kind, msg));
            rec.valid_completion = Some(false);
            rec.first_blocker = Some(abort_echo_blocker("dev.rewind.rt.RewindAbortError", msg));
            assert_eq!(
                classify_outcome(&rec),
                OutcomeClass::StepBudgetExhausted,
                "{kind}: {msg}"
            );
            assert!(!is_schedule_verdict_failure(&rec), "{kind}: {msg}");
            assert!(is_in_target_scheduler_abort(&rec), "{kind}: {msg}");
            assert_eq!(
                evidence_eligibility(&rec),
                Err(EvidenceIneligible::StepBudgetExhausted)
            );
        }
        // A virtual-time timeout and a wall timeout are not budget stops.
        let mut vt = base_test_record(RunStatus::Timeout);
        vt.failure = Some(make_failure("timeout", "virtual timeout exceeded (1000ns)"));
        assert_eq!(classify_outcome(&vt), OutcomeClass::TargetFailure);
        let mut wall = base_test_record(RunStatus::Timeout);
        wall.failure = Some(make_failure("wall_timeout", "max_steps exceeded (100)"));
        assert_eq!(classify_outcome(&wall), OutcomeClass::EnvironmentFailure);
        // A Fail whose message quotes the budget text stays a product failure.
        let mut quoted = base_test_record(RunStatus::Fail);
        quoted.failure = Some(make_failure("timeout", "max_steps exceeded (100)"));
        assert_eq!(classify_outcome(&quoted), OutcomeClass::TargetFailure);
    }

    #[test]
    fn step_budget_exhausted_breakdown_is_invalid_and_blocks_confidence() {
        let mut budget = base_test_record(RunStatus::Timeout);
        budget.failure = Some(make_failure("step_budget_exhausted", "max_steps exceeded (12)"));
        budget.max_steps = 12;
        budget.run_id = "budget1".to_string();
        let mut records: Vec<RunRecord> =
            (0..10).map(|_| base_test_record(RunStatus::Pass)).collect();
        records.push(budget);
        let bd = OutcomeBreakdown::from_records(&records);
        assert_eq!(bd.step_budget_exhausted, 1);
        assert_eq!(bd.target_failure, 0);
        assert_eq!(bd.valid_runs(), 10);
        assert_eq!(bd.invalid_runs(), 1);
        assert_eq!(bd.total_runs(), 11);
        assert_eq!(bd.confidence_bound_95(5), None);
        let val = serde_json::to_value(bd).unwrap();
        assert_eq!(val["stepBudgetExhausted"], 1);
        // Old JSON without the field still parses.
        let old: OutcomeBreakdown = serde_json::from_str(
            r#"{"targetPass":1,"targetFailure":0,"instrumentationAbort":0,"environmentFailure":0,"harnessError":0,"targetNotReached":0}"#,
        )
        .unwrap();
        assert_eq!(old.step_budget_exhausted, 0);
        assert_eq!(OutcomeClass::StepBudgetExhausted.to_string(), "step_budget_exhausted");
        assert!(!OutcomeClass::StepBudgetExhausted.is_valid_run());
        let note = step_budget_exhausted_guidance(&records).unwrap();
        assert_eq!(
            note,
            "1 run(s) exhausted the step budget (--max-steps 12): not a pass and not a product failure; raise --max-steps, or investigate a livelock with `rewind inspect where budget1`"
        );
        assert_eq!(step_budget_exhausted_guidance(&records[..10]), None);
    }

    #[test]
    fn evidence_eligibility_pass_without_target_entry_or_valid_completion_is_not_target_pass() {
        let mut no_entry = base_test_record(RunStatus::Pass);
        no_entry.target_entry = Some(false);
        assert_eq!(classify_outcome(&no_entry), OutcomeClass::TargetNotReached);
        let mut invalid = base_test_record(RunStatus::Pass);
        invalid.valid_completion = Some(false);
        assert_eq!(classify_outcome(&invalid), OutcomeClass::TargetNotReached);
        assert_eq!(OutcomeBreakdown::from_records(&[no_entry, invalid]).valid_runs(), 0);
    }

    #[test]
    fn evidence_eligibility_is_the_shared_rule() {
        use EvidenceIneligible as E;
        assert_eq!(
            evidence_eligibility(&base_test_record(RunStatus::Pass)),
            Ok(EvidenceKind::Pass)
        );
        let mut fail = base_test_record(RunStatus::Fail);
        fail.failure = Some(make_failure("assertion", "expected 1 got 2"));
        assert_eq!(evidence_eligibility(&fail), Ok(EvidenceKind::Failure));

        let mut pass_blocker = base_test_record(RunStatus::Pass);
        pass_blocker.first_blocker = Some(abort_echo_blocker("java.lang.Error", "boom"));
        assert_eq!(evidence_eligibility(&pass_blocker), Err(E::SetupBlocker));

        let mut fail_blocker = fail.clone();
        fail_blocker.first_blocker = Some(abort_echo_blocker("java.lang.Error", "boom"));
        assert_eq!(evidence_eligibility(&fail_blocker), Err(E::SetupBlocker));

        let mut fail_invalid = fail.clone();
        fail_invalid.valid_completion = Some(false);
        assert_eq!(evidence_eligibility(&fail_invalid), Err(E::InvalidCompletion));

        // The scheduler-abort echo of a deadlock is eligible failure evidence.
        let msg = "deadlock detected: T1 -> T2";
        let mut dl = base_test_record(RunStatus::Deadlock);
        dl.failure = Some(make_failure("deadlock", msg));
        dl.valid_completion = Some(false);
        dl.first_blocker = Some(abort_echo_blocker("dev.rewind.rt.RewindAbortError", msg));
        assert_eq!(evidence_eligibility(&dl), Ok(EvidenceKind::Failure));

        let mut not_entered = fail.clone();
        not_entered.target_entry = Some(false);
        assert_eq!(evidence_eligibility(&not_entered), Err(E::TargetNotEntered));

        let mut not_reached = base_test_record(RunStatus::Pass);
        not_reached.target_reached = Some(false);
        assert_eq!(evidence_eligibility(&not_reached), Err(E::TargetNotReached));

        let mut non_replayable = fail.clone();
        non_replayable.replayable = Some(false);
        assert_eq!(evidence_eligibility(&non_replayable), Err(E::NotReplayable));

        let mut unmanaged = base_test_record(RunStatus::Pass);
        unmanaged.unmanaged_threads_observed = Some(2);
        assert_eq!(evidence_eligibility(&unmanaged), Err(E::UnmanagedThreads));

        let harness = base_test_record(RunStatus::HarnessError);
        assert_eq!(evidence_eligibility(&harness), Err(E::HarnessError));
        assert_eq!(E::NotReplayable.as_str(), "not_replayable");
    }

    #[test]
    fn outcome_breakdown_counts_valid_runs_and_computes_confidence_over_valid_runs_only() {
        let mut not_reached = base_test_record(RunStatus::Pass);
        not_reached.target_reached = Some(false);

        let mut env_fail = base_test_record(RunStatus::Timeout);
        env_fail.failure = Some(make_failure("wall_timeout", "timed out"));

        let abort = base_test_record(RunStatus::UnmanagedError);

        let mut records = Vec::new();
        for _ in 0..10 {
            records.push(base_test_record(RunStatus::Pass));
        }
        records.push(not_reached);
        records.push(env_fail);
        records.push(abort);

        let bd = OutcomeBreakdown::from_records(&records);
        assert_eq!(bd.target_pass, 10);
        assert_eq!(bd.target_failure, 0);
        assert_eq!(bd.target_not_reached, 1);
        assert_eq!(bd.environment_failure, 1);
        assert_eq!(bd.instrumentation_abort, 1);
        assert_eq!(bd.harness_error, 0);
        assert_eq!(bd.valid_runs(), 10);
        assert_eq!(bd.invalid_runs(), 3);
        assert_eq!(bd.total_runs(), 13);

        let expected_ub = crate::analysis::zero_failure_confidence_upper_bound(10, 0.95).unwrap();
        let actual_ub = bd.confidence_bound_95(3).unwrap();
        assert!((actual_ub - expected_ub).abs() < 1e-12);

        // Zero distinct schedules -> None
        assert_eq!(bd.confidence_bound_95(0), None);
        assert_eq!(bd.confidence_bound_95(1), None);
        assert!(bd.confidence_bound_95(2).is_some());

        // Any harness_error -> None
        let mut with_harness = bd;
        with_harness.add_outcome(OutcomeClass::HarnessError);
        assert_eq!(with_harness.confidence_bound_95(3), None);

        // Any target_failure -> None
        let mut with_fail = bd;
        with_fail.add_outcome(OutcomeClass::TargetFailure);
        assert_eq!(with_fail.confidence_bound_95(3), None);

        // Zero valid_runs -> None
        let only_invalid = OutcomeBreakdown::from_records(&[base_test_record(RunStatus::UnmanagedError)]);
        assert_eq!(only_invalid.valid_runs(), 0);
        assert_eq!(only_invalid.confidence_bound_95(1), None);
    }

    #[test]
    fn outcome_class_and_breakdown_serde_roundtrip() {
        assert_eq!(OutcomeClass::TargetPass.to_string(), "target_pass");
        assert_eq!(OutcomeClass::TargetFailure.to_string(), "target_failure");
        assert_eq!(
            OutcomeClass::InstrumentationAbort.to_string(),
            "instrumentation_abort"
        );
        assert_eq!(
            OutcomeClass::EnvironmentFailure.to_string(),
            "environment_failure"
        );
        assert_eq!(OutcomeClass::HarnessError.to_string(), "harness_error");
        assert_eq!(
            OutcomeClass::TargetNotReached.to_string(),
            "target_not_reached"
        );

        let encoded = serde_json::to_string(&OutcomeClass::TargetNotReached).unwrap();
        assert_eq!(encoded, "\"target_not_reached\"");
        let decoded: OutcomeClass = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, OutcomeClass::TargetNotReached);

        let bd = OutcomeBreakdown {
            target_pass: 5,
            target_failure: 1,
            instrumentation_abort: 2,
            environment_failure: 3,
            harness_error: 0,
            target_not_reached: 4,
            step_budget_exhausted: 0,
        };
        let bd_val = serde_json::to_value(bd).unwrap();
        assert_eq!(bd_val["targetPass"], 5);
        assert_eq!(bd_val["targetFailure"], 1);
        assert_eq!(bd_val["instrumentationAbort"], 2);
        assert_eq!(bd_val["environmentFailure"], 3);
        assert_eq!(bd_val["harnessError"], 0);
        assert_eq!(bd_val["targetNotReached"], 4);
    }

    #[test]
    fn run_record_unmanaged_threads_backward_compat_and_roundtrip() {
        let legacy = r#"{
            "formatVersion": 1,
            "runId": "r1",
            "runtime": "jvm",
            "runtimeVersion": "21",
            "target": "Suite#test",
            "command": ["java"],
            "inputsHash": "sha256:00",
            "strategy": "pct",
            "seed": 1,
            "depth": 3,
            "maxSteps": 100,
            "timeoutVirtualNs": 1000,
            "parentRunId": null,
            "forkFromStep": null,
            "status": "pass",
            "exitCode": 0,
            "steps": 5,
            "virtualTimeNs": 10,
            "eventCount": 5,
            "eventHash": "sha256:11",
            "failure": null,
            "startedAtUtc": "2026-01-01T00:00:00Z",
            "durationMs": 2
        }"#;

        let mut rec: RunRecord = serde_json::from_str(legacy).unwrap();
        assert_eq!(rec.unmanaged_threads_observed, None);
        assert_eq!(rec.unmanaged_thread_names, None);

        let default_json = serde_json::to_string(&rec).unwrap();
        assert!(!default_json.contains("unmanagedThreadsObserved"));
        assert!(!default_json.contains("unmanagedThreadNames"));

        rec.unmanaged_threads_observed = Some(2);
        rec.unmanaged_thread_names = Some(vec!["ForkJoinPool-1".to_string(), "bg-worker".to_string()]);
        let val = serde_json::to_value(&rec).unwrap();
        assert_eq!(val["unmanagedThreadsObserved"], 2);
        assert_eq!(
            val["unmanagedThreadNames"],
            serde_json::json!(["ForkJoinPool-1", "bg-worker"])
        );

        let roundtrip: RunRecord = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip.unmanaged_threads_observed, Some(2));
        assert_eq!(
            roundtrip.unmanaged_thread_names,
            Some(vec!["ForkJoinPool-1".to_string(), "bg-worker".to_string()])
        );
    }

    #[test]
    fn worker_config_protocol_version_and_worker_result_unmanaged_roundtrip() {
        let legacy_cfg = r#"{
            "runId": "r1",
            "runDir": "/tmp/r1",
            "mode": "run",
            "strategy": "pct",
            "seed": 0,
            "depth": 3,
            "maxSteps": 100,
            "timeoutVirtualNs": 1000,
            "forkFromStep": null,
            "parentSchedulePath": null,
            "parentEventsPath": null,
            "target": "t",
            "targetKind": "pytest",
            "preemptOn": "line",
            "debug": false,
            "unmanagedBlockMs": 2000
        }"#;
        let mut cfg: WorkerConfig = serde_json::from_str(legacy_cfg).unwrap();
        assert_eq!(cfg.protocol_version, None);
        assert!(!serde_json::to_string(&cfg)
            .unwrap()
            .contains("protocolVersion"));

        cfg.protocol_version = Some(CLI_PROTOCOL_VERSION);
        let cfg_val = serde_json::to_value(&cfg).unwrap();
        assert_eq!(cfg_val["protocolVersion"], CLI_PROTOCOL_VERSION);
        let cfg_roundtrip: WorkerConfig = serde_json::from_value(cfg_val).unwrap();
        assert_eq!(cfg_roundtrip.protocol_version, Some(CLI_PROTOCOL_VERSION));

        let legacy_res = r#"{
            "status": "pass",
            "exitCode": 0,
            "steps": 1,
            "virtualTimeNs": 0,
            "eventCount": 1,
            "eventHash": "sha256:aa",
            "failure": null
        }"#;
        let mut res: WorkerResult = serde_json::from_str(legacy_res).unwrap();
        assert_eq!(res.unmanaged_threads_observed, None);
        assert_eq!(res.unmanaged_thread_names, None);
        let res_default_json = serde_json::to_string(&res).unwrap();
        assert!(!res_default_json.contains("unmanagedThreadsObserved"));
        assert!(!res_default_json.contains("unmanagedThreadNames"));

        res.unmanaged_threads_observed = Some(3);
        res.unmanaged_thread_names = Some(vec!["timer-0".to_string()]);
        let res_val = serde_json::to_value(&res).unwrap();
        assert_eq!(res_val["unmanagedThreadsObserved"], 3);
        assert_eq!(res_val["unmanagedThreadNames"], serde_json::json!(["timer-0"]));
        let res_roundtrip: WorkerResult = serde_json::from_value(res_val).unwrap();
        assert_eq!(res_roundtrip.unmanaged_threads_observed, Some(3));
        assert_eq!(
            res_roundtrip.unmanaged_thread_names,
            Some(vec!["timer-0".to_string()])
        );
    }

    #[test]
    fn worker_config_turbo_prefix_until_step_roundtrip_and_compat() {
        let legacy_cfg = r#"{
            "runId": "r1",
            "runDir": "/tmp/r1",
            "mode": "run",
            "strategy": "pct",
            "seed": 0,
            "depth": 3,
            "maxSteps": 100,
            "timeoutVirtualNs": 1000,
            "forkFromStep": null,
            "parentSchedulePath": null,
            "parentEventsPath": null,
            "target": "t",
            "targetKind": "pytest",
            "preemptOn": "line",
            "debug": false,
            "unmanagedBlockMs": 2000
        }"#;
        let mut cfg: WorkerConfig = serde_json::from_str(legacy_cfg).unwrap();
        assert_eq!(cfg.turbo_prefix_until_step, None);
        assert!(!serde_json::to_string(&cfg)
            .unwrap()
            .contains("turboPrefixUntilStep"));

        cfg.turbo_prefix_until_step = Some(42);
        let cfg_val = serde_json::to_value(&cfg).unwrap();
        assert_eq!(cfg_val["turboPrefixUntilStep"], 42);
        let cfg_roundtrip: WorkerConfig = serde_json::from_value(cfg_val).unwrap();
        assert_eq!(cfg_roundtrip.turbo_prefix_until_step, Some(42));
    }

    #[test]
    fn linkage_corruption_patterns_classify_as_instrumentation_abort_above_harness_error() {
        let patterns = [
            "java.lang.IncompatibleClassChangeError: foo",
            "class Bar does not implement Collection",
            "class Bar does not implement java.util.Collection",
            "java.lang.VerifyError: Bad type on operand stack",
            "java.lang.ClassFormatError: Truncated class file",
            "java.lang.ClassCircularityError: dev/rewind/agent/Hook",
            "java.lang.IllegalAccessError: illegal lookupClass: class Foo",
            "java.lang.NoSuchMethodError: 'void dev.rewind.agent.Runtime.enter()'",
            "java.lang.NoClassDefFoundError: dev/rewind/agent/Runtime",
            "java.lang.AbstractMethodError: Receiver class Foo does not implement RewindTask",
        ];

        for pat in patterns {
            assert!(
                looks_like_instrumentation_linkage_corruption(pat),
                "expected linkage corruption match for: {pat}"
            );
            assert!(
                !looks_like_test_framework_assertion_failure(pat),
                "linkage corruption must not look like assertion failure: {pat}"
            );

            // Even with RunStatus::Fail or RunStatus::HarnessError, Priority 0 returns InstrumentationAbort
            for status in [RunStatus::Fail, RunStatus::HarnessError, RunStatus::Error] {
                let mut rec = base_test_record(status);
                rec.failure = Some(make_failure("exception", pat));
                assert_eq!(
                    classify_outcome(&rec),
                    OutcomeClass::InstrumentationAbort,
                    "status={status:?} pattern={pat}"
                );
            }

            // Also via failure.kind
            let mut rec_kind = base_test_record(RunStatus::HarnessError);
            rec_kind.failure = Some(make_failure(pat, "unrelated message"));
            assert_eq!(classify_outcome(&rec_kind), OutcomeClass::InstrumentationAbort);

            // Also via first_blocker.exception_type or first_blocker.message
            let mut rec_blocker_exc = base_test_record(RunStatus::Fail);
            rec_blocker_exc.first_blocker = Some(BlockerInfo {
                phase: "execute".to_string(),
                exception_type: Some(pat.to_string()),
                message: "failed".to_string(),
                ..Default::default()
            });
            assert_eq!(
                classify_outcome(&rec_blocker_exc),
                OutcomeClass::InstrumentationAbort
            );

            let mut rec_blocker_msg = base_test_record(RunStatus::Fail);
            rec_blocker_msg.first_blocker = Some(BlockerInfo {
                phase: "execute".to_string(),
                message: pat.to_string(),
                ..Default::default()
            });
            assert_eq!(
                classify_outcome(&rec_blocker_msg),
                OutcomeClass::InstrumentationAbort
            );
        }

        // Non-rewind NoSuchMethodError is NOT linkage corruption
        assert!(!looks_like_instrumentation_linkage_corruption(
            "java.lang.NoSuchMethodError: com.example.Foo.bar()"
        ));
        assert!(!looks_like_instrumentation_linkage_corruption(
            "java.lang.AbstractMethodError: com.example.Foo.bar()"
        ));

        // Linkage corruption runs are excluded from OutcomeBreakdown::valid_runs()
        let mut corrupt = base_test_record(RunStatus::Fail);
        corrupt.failure = Some(make_failure(
            "exception",
            "java.lang.VerifyError: Bad return type",
        ));
        let bd = OutcomeBreakdown::from_records(&[corrupt, base_test_record(RunStatus::Pass)]);
        assert_eq!(bd.instrumentation_abort, 1);
        assert_eq!(bd.target_pass, 1);
        assert_eq!(bd.valid_runs(), 1);
        assert_eq!(bd.invalid_runs(), 1);
    }

    #[test]
    fn test_framework_assertion_failure_detection() {
        for msg in [
            "java.lang.AssertionError: expected true",
            "org.opentest4j.AssertionFailedError: expected: <1> but was: <2>",
            "junit.framework.ComparisonFailure: expected:<[a]> but was:<[b]>",
            "org.scalatest.exceptions.TestFailedException: 1 did not equal 2",
            "FAILED: testConcurrentInsert",
            "FAILED: com.example.MyTest.testFoo",
            "FAILED: com.acme.ServiceTest#testRetry expected true",
            "  FAILED: com.example.BootstrapTest.testInit",
            "org.testng.Assert.fail(Assert.java:110)",
        ] {
            assert!(
                looks_like_test_framework_assertion_failure(msg),
                "expected true for: {msg}"
            );
        }

        // Linkage corruption combined with AssertionError text still returns false
        assert!(!looks_like_test_framework_assertion_failure(
            "java.lang.VerifyError wrapping AssertionError"
        ));
        // Lowercase "failed:" without TestNG uppercase "FAILED:" must not match
        assert!(!looks_like_test_framework_assertion_failure(
            "build failed: network timeout"
        ));
        // Generic bootstrap/agent FAILED logs must not false-positive as TestNG test failures
        for non_test_failed in [
            "Bootstrap FAILED: could not init",
            "Agent initialization FAILED: missing jar",
            "FAILED: bootstrap could not init",
            "FAILED: agent setup error",
            "FAILED: Error: something broke",
        ] {
            assert!(
                !looks_like_test_framework_assertion_failure(non_test_failed),
                "expected false for: {non_test_failed}"
            );
        }
    }

    #[test]
    fn classify_outcome_treats_assertion_failure_mentioning_verify_error_as_target_failure() {
        let mut rec_assertion_kind = base_test_record(RunStatus::Fail);
        rec_assertion_kind.failure = Some(make_failure(
            "assertion_failure",
            "AssertionError: expected VerifyError",
        ));
        assert_eq!(
            classify_outcome(&rec_assertion_kind),
            OutcomeClass::TargetFailure
        );

        let mut rec_msg_only = base_test_record(RunStatus::Fail);
        rec_msg_only.failure = Some(make_failure(
            "assertion_failure",
            "expected VerifyError to be thrown",
        ));
        assert_eq!(classify_outcome(&rec_msg_only), OutcomeClass::TargetFailure);

        let mut rec_exc_kind = base_test_record(RunStatus::Fail);
        rec_exc_kind.failure = Some(make_failure(
            "exception",
            "java.lang.AssertionError: expected VerifyError",
        ));
        assert_eq!(classify_outcome(&rec_exc_kind), OutcomeClass::TargetFailure);

        // Actual uncaught VerifyError still classifies as InstrumentationAbort
        let mut actual_verify_err = base_test_record(RunStatus::Fail);
        actual_verify_err.failure = Some(make_failure(
            "exception",
            "java.lang.VerifyError: Bad type on operand stack",
        ));
        assert_eq!(
            classify_outcome(&actual_verify_err),
            OutcomeClass::InstrumentationAbort
        );
    }

    #[test]
    fn expected_signature_parsing_file_merge_describe_and_matching() {
        let mut sig = ExpectedSignature::from_exprs(&[
            "  ".to_string(),
            "stack:com.example.OrderService.place".to_string(),
            "assert:race lost".to_string(),
            "assertion:expected 2".to_string(),
            "exception:IllegalStateException".to_string(),
            "rpc:UNAVAILABLE".to_string(),
            "rpc_method:/orders.v1.OrderSvc/Create".to_string(),
            "plain substring".to_string(),
        ]);
        assert!(!sig.is_empty());
        assert_eq!(sig.stack_contains, vec!["com.example.OrderService.place"]);
        assert_eq!(
            sig.assertion_contains,
            vec!["race lost", "expected 2", "plain substring"]
        );
        assert_eq!(sig.exception_type.as_deref(), Some("IllegalStateException"));
        assert_eq!(sig.rpc_status.as_deref(), Some("UNAVAILABLE"));
        assert_eq!(
            sig.rpc_method.as_deref(),
            Some("/orders.v1.OrderSvc/Create")
        );

        let desc = sig.describe();
        assert!(desc.contains("exception:IllegalStateException"));
        assert!(desc.contains("stack:com.example.OrderService.place"));
        assert!(desc.contains("assert:race lost"));
        assert!(desc.contains("rpc:UNAVAILABLE"));
        assert!(desc.contains("rpc_method:/orders.v1.OrderSvc/Create"));

        // exc: and rpc_status: aliases + merge
        let mut other = ExpectedSignature::default();
        other.parse_expr("exc:NullPointerException");
        other.parse_expr("rpc_status:DEADLINE_EXCEEDED");
        other.parse_expr("stack:Helper.run");
        sig.merge(other);
        assert_eq!(sig.exception_type.as_deref(), Some("NullPointerException"));
        assert_eq!(sig.rpc_status.as_deref(), Some("DEADLINE_EXCEEDED"));
        assert_eq!(
            sig.stack_contains,
            vec!["com.example.OrderService.place", "Helper.run"]
        );

        // from_file: line-based and JSON
        let dir = tempfile::tempdir().unwrap();
        let line_file = dir.path().join("sig.txt");
        std::fs::write(
            &line_file,
            "# comment\n\nstack:Foo.bar\nassert:boom\nexc:AssertionError\n",
        )
        .unwrap();
        let from_lines = ExpectedSignature::from_file(&line_file).unwrap();
        assert_eq!(from_lines.stack_contains, vec!["Foo.bar"]);
        assert_eq!(from_lines.assertion_contains, vec!["boom"]);
        assert_eq!(from_lines.exception_type.as_deref(), Some("AssertionError"));

        let json_file = dir.path().join("sig.json");
        std::fs::write(
            &json_file,
            r#"{"stackContains":["Foo.bar"],"assertionContains":["boom"],"exceptionType":"AssertionError","rpcStatus":"ABORTED","rpcMethod":"/Svc/Op"}"#,
        )
        .unwrap();
        let from_json = ExpectedSignature::from_file(&json_file).unwrap();
        assert_eq!(from_json.rpc_status.as_deref(), Some("ABORTED"));
        assert_eq!(from_json.rpc_method.as_deref(), Some("/Svc/Op"));

        // matches_run
        let pass_rec = base_test_record(RunStatus::Pass);
        assert!(!from_json.matches_run(&pass_rec));
        assert!(!ExpectedSignature::default().matches_run(&base_test_record(RunStatus::Fail)));

        let mut fail_rec = base_test_record(RunStatus::Fail);
        fail_rec.failure = Some(FailureInfo {
            kind: "java.lang.AssertionError".to_string(),
            message: "BOOM: rpc status ABORTED".to_string(),
            step: Some(3),
            thread: Some("T1".to_string()),
            location: Some(LocationInfo {
                file: "Foo.java".to_string(),
                line: Some(12),
                function: Some("Foo.bar".to_string()),
            }),
            deadlock: None,
            divergence: None,
        });
        fail_rec.fault_telemetry = Some(FaultTelemetry {
            configured: true,
            target_call_reached: true,
            fault_matched: true,
            fault_injected: true,
            matched_rules: vec!["rule1".to_string()],
            observed_calls: vec!["grpc:/Svc/Op".to_string()],
            ..Default::default()
        });
        assert!(from_json.matches_run(&fail_rec));

        // Missing one clause (AND semantics) -> false
        let mut partial_rec = fail_rec.clone();
        partial_rec.fault_telemetry = None;
        assert!(!from_json.matches_run(&partial_rec));
    }

    #[test]
    fn perturbation_detection_and_tagging_and_new_fields_serde_roundtrip() {
        let mut p = PerturbationConfig::default();
        assert_eq!(detect_active_perturbation_kind(&p), None);
        p.sleep_jitter_pct = Some(20);
        assert_eq!(
            detect_active_perturbation_kind(&p).as_deref(),
            Some("sleep_jitter")
        );
        p.queue_delay_max_ms = Some(50);
        assert_eq!(
            detect_active_perturbation_kind(&p).as_deref(),
            Some("queue_delay")
        );
        p.timeout_chaos = true;
        assert_eq!(
            detect_active_perturbation_kind(&p).as_deref(),
            Some("timeout_chaos")
        );

        let sig = ExpectedSignature::from_exprs(&["assert:expected 42".to_string()]);
        let mut rec = base_test_record(RunStatus::Fail);
        rec.perturbations.spurious_wakeups = true;
        rec.failure = Some(make_failure("exception", "Thread never woke up in wait()"));
        tag_perturbation_and_signature(&mut rec, Some(&sig), None);
        assert_eq!(rec.signature_matched, Some(false));
        assert_eq!(rec.matched_signature, None);
        assert_eq!(rec.perturbation_induced, Some(true));
        assert_eq!(rec.perturbation_kind.as_deref(), Some("spurious_wakeups"));

        // Matching signature without timeout/perturbation markers -> not perturbation_induced
        let mut rec_match = base_test_record(RunStatus::Fail);
        rec_match.perturbations.clock_chaos = true;
        rec_match.failure = Some(make_failure("assertion", "expected 42 got 41"));
        tag_perturbation_and_signature(&mut rec_match, Some(&sig), None);
        assert_eq!(rec_match.signature_matched, Some(true));
        assert_eq!(
            rec_match.matched_signature.as_deref(),
            Some("assert:expected 42")
        );
        assert_eq!(rec_match.perturbation_induced, None);
        assert_eq!(rec_match.perturbation_kind, None);

        // Serde roundtrip for new RunRecord and WorkerResult fields + omission when None
        let clean = base_test_record(RunStatus::Pass);
        let clean_json = serde_json::to_string(&clean).unwrap();
        for omitted in [
            "targetEntry",
            "assertionEntry",
            "causalBoundaryReached",
            "validCompletion",
            "firstBlocker",
            "faultTelemetry",
            "perturbationInduced",
            "perturbationKind",
            "signatureMatched",
            "matchedSignature",
        ] {
            assert!(
                !clean_json.contains(omitted),
                "unexpected key {omitted} in {clean_json}"
            );
        }

        rec.target_entry = Some(true);
        rec.assertion_entry = Some(false);
        rec.causal_boundary_reached = Some(true);
        rec.valid_completion = Some(false);
        rec.first_blocker = Some(BlockerInfo {
            phase: "assertion".to_string(),
            class_name: Some("com.example.Test".to_string()),
            exception_type: Some("TimeoutException".to_string()),
            message: "timed out".to_string(),
            stack_top: Some("com.example.Test.run(Test.java:10)".to_string()),
        });
        rec.fault_telemetry = Some(FaultTelemetry {
            configured: true,
            target_call_reached: true,
            fault_matched: false,
            fault_injected: false,
            matched_rules: vec![],
            observed_calls: vec!["http://api/orders".to_string()],
            ..Default::default()
        });
        let val = serde_json::to_value(&rec).unwrap();
        assert_eq!(val["targetEntry"], true);
        assert_eq!(val["assertionEntry"], false);
        assert_eq!(val["causalBoundaryReached"], true);
        assert_eq!(val["validCompletion"], false);
        assert_eq!(val["firstBlocker"]["phase"], "assertion");
        assert_eq!(val["faultTelemetry"]["configured"], true);
        assert_eq!(val["perturbationInduced"], true);
        assert_eq!(val["perturbationKind"], "spurious_wakeups");
        assert_eq!(val["signatureMatched"], false);

        let decoded: RunRecord = serde_json::from_value(val).unwrap();
        assert_eq!(decoded.target_entry, Some(true));
        assert_eq!(decoded.assertion_entry, Some(false));
        assert_eq!(decoded.causal_boundary_reached, Some(true));
        assert_eq!(decoded.valid_completion, Some(false));
        assert_eq!(decoded.first_blocker, rec.first_blocker);
        assert_eq!(decoded.fault_telemetry, rec.fault_telemetry);
        assert_eq!(decoded.perturbation_induced, Some(true));
        assert_eq!(decoded.perturbation_kind.as_deref(), Some("spurious_wakeups"));
        assert_eq!(decoded.signature_matched, Some(false));

        // WorkerResult roundtrip + snake_case alias deserialization
        let wr_snake = r#"{
            "status": "fail",
            "exitCode": 1,
            "steps": 5,
            "virtualTimeNs": 100,
            "eventCount": 5,
            "eventHash": "sha256:aa",
            "failure": null,
            "target_entry": true,
            "assertion_entry": false,
            "causal_boundary_reached": true,
            "valid_completion": false,
            "first_blocker": {
                "phase": "setup",
                "class_name": "Foo",
                "exception_type": "ISE",
                "message": "bad",
                "stack_top": "Foo.init(Foo.java:1)"
            },
            "fault_telemetry": {
                "configured": true,
                "target_call_reached": true,
                "fault_matched": true,
                "fault_injected": false,
                "matched_rules": ["r1"],
                "observed_calls": ["c1"]
            }
        }"#;
        let wr: WorkerResult = serde_json::from_str(wr_snake).unwrap();
        assert_eq!(wr.target_entry, Some(true));
        assert_eq!(wr.assertion_entry, Some(false));
        assert_eq!(wr.causal_boundary_reached, Some(true));
        assert_eq!(wr.valid_completion, Some(false));
        assert_eq!(
            wr.first_blocker.as_ref().and_then(|b| b.class_name.as_deref()),
            Some("Foo")
        );
        assert!(wr.fault_telemetry.as_ref().unwrap().fault_matched);
        let wr_json = serde_json::to_string(&wr).unwrap();
        assert!(wr_json.contains("\"targetEntry\":true"));
        assert!(wr_json.contains("\"faultTelemetry\""));
    }

    #[test]
    fn fault_telemetry_serde_counts_aliases_and_zero_omission() {
        let zero_counts = FaultTelemetry {
            configured: true,
            ..Default::default()
        };
        let zero_json = serde_json::to_string(&zero_counts).unwrap();
        for omitted in [
            "ruleCount",
            "targetCallCount",
            "faultMatchCount",
            "faultInjectCount",
            "matchedRules",
            "observedCalls",
        ] {
            assert!(!zero_json.contains(omitted), "unexpected {omitted} in {zero_json}");
        }

        let snake = r#"{
            "configured": true,
            "rule_count": 2,
            "target_call_reached": true,
            "target_call_count": 4,
            "fault_matched": true,
            "fault_match_count": 3,
            "fault_injected": true,
            "fault_inject_count": 1,
            "matched_rules": ["r1"],
            "observed_calls": ["http://example.com"]
        }"#;
        let parsed: FaultTelemetry = serde_json::from_str(snake).unwrap();
        assert_eq!(parsed.rule_count, 2);
        assert_eq!(parsed.target_call_count, 4);
        assert_eq!(parsed.fault_match_count, 3);
        assert_eq!(parsed.fault_inject_count, 1);
        assert_eq!(parsed.matched_rules, vec!["r1"]);
        assert_eq!(parsed.observed_calls, vec!["http://example.com"]);

        let camel_val = serde_json::to_value(&parsed).unwrap();
        assert_eq!(camel_val["ruleCount"], 2);
        assert_eq!(camel_val["targetCallCount"], 4);
        assert_eq!(camel_val["faultMatchCount"], 3);
        assert_eq!(camel_val["faultInjectCount"], 1);
        let roundtrip: FaultTelemetry = serde_json::from_value(camel_val).unwrap();
        assert_eq!(roundtrip, parsed);
    }

    #[test]
    fn python_stack_signature_matches_ci_and_local_run_record_formats() {
        let sig = ExpectedSignature {
            exception_type: Some("AssertionError".to_string()),
            stack_contains: vec!["/home/runner/work/app/tests/test_race.py:42:test_counter".to_string()],
            ..Default::default()
        };

        // 1. RunRecord whose failure.location produces `"/Users/dev/app/tests/test_race.py 42 test_counter"`.
        let mut rec_loc = base_test_record(RunStatus::Fail);
        rec_loc.runtime = RuntimeKind::Python;
        rec_loc.failure = Some(FailureInfo {
            kind: "AssertionError".to_string(),
            message: "counter mismatch".to_string(),
            step: Some(7),
            thread: Some("T0".to_string()),
            location: Some(LocationInfo {
                file: "/Users/dev/app/tests/test_race.py".to_string(),
                line: Some(42),
                function: Some("test_counter".to_string()),
            }),
            deadlock: None,
            divergence: None,
        });
        assert!(sig.matches_run(&rec_loc));

        // 2. RunRecord whose failure.message / first_blocker.stack_top has Python traceback format.
        let mut rec_tb = base_test_record(RunStatus::Fail);
        rec_tb.runtime = RuntimeKind::Python;
        rec_tb.failure = Some(FailureInfo {
            kind: "AssertionError".to_string(),
            message: "File \"/Users/dev/app/tests/test_race.py\", line 42, in test_counter\nassert 1 == 2".to_string(),
            step: Some(7),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        assert!(sig.matches_run(&rec_tb));

        // 3. Windows backslash path in blocker stack_top.
        let mut rec_win = base_test_record(RunStatus::Fail);
        rec_win.runtime = RuntimeKind::Python;
        rec_win.failure = Some(make_failure("AssertionError", "boom"));
        rec_win.first_blocker = Some(BlockerInfo {
            phase: "assertion".to_string(),
            class_name: None,
            exception_type: Some("AssertionError".to_string()),
            message: "boom".to_string(),
            stack_top: Some("C:\\repo\\tests\\test_race.py:42:test_counter".to_string()),
        });
        assert!(sig.matches_run(&rec_win));

        // 4. Different line number must NOT falsely match (e.g. 420 vs 42).
        let mut rec_wrong_line = rec_loc.clone();
        rec_wrong_line.failure.as_mut().unwrap().location.as_mut().unwrap().line = Some(420);
        assert!(!sig.matches_run(&rec_wrong_line));
    }

    #[test]
    fn contradictory_passing_records_are_never_classified_as_target_pass() {
        let mut bad_exit = base_test_record(RunStatus::Pass);
        bad_exit.exit_code = 2;
        assert_eq!(classify_outcome(&bad_exit), OutcomeClass::InstrumentationAbort);
        assert_eq!(
            evidence_eligibility(&bad_exit),
            Err(EvidenceIneligible::InstrumentationAbort)
        );

        let mut env_exit_137 = base_test_record(RunStatus::Pass);
        env_exit_137.exit_code = 137;
        assert_eq!(
            classify_outcome(&env_exit_137),
            OutcomeClass::EnvironmentFailure
        );
        assert_eq!(
            evidence_eligibility(&env_exit_137),
            Err(EvidenceIneligible::EnvironmentFailure)
        );

        let mut pass_with_harness_err = base_test_record(RunStatus::Pass);
        pass_with_harness_err.failure =
            Some(make_failure("agent_bootstrap_error", "agent failed"));
        assert_eq!(
            classify_outcome(&pass_with_harness_err),
            OutcomeClass::HarnessError
        );
        assert_eq!(
            evidence_eligibility(&pass_with_harness_err),
            Err(EvidenceIneligible::HarnessError)
        );

        let mut pass_with_failure = base_test_record(RunStatus::Pass);
        pass_with_failure.failure = Some(make_failure("nonzero_exit", "failed in shutdown"));
        assert_eq!(
            classify_outcome(&pass_with_failure),
            OutcomeClass::InstrumentationAbort
        );
        assert_eq!(
            evidence_eligibility(&pass_with_failure),
            Err(EvidenceIneligible::InstrumentationAbort)
        );

        let mut err_not_entered = base_test_record(RunStatus::Error);
        err_not_entered.target_entry = Some(false);
        assert_eq!(
            classify_outcome(&err_not_entered),
            OutcomeClass::TargetNotReached
        );
    }
}
