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
    #[serde(default, skip_serializing_if = "is_false")]
    pub clock_chaos: bool,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "clockEpochPreset")]
    pub clock_epoch: Option<ClockEpoch>,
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
}

impl PerturbationConfig {
    /// Returns `true` iff every perturbation option is disabled/unset.
    pub fn is_default(&self) -> bool {
        !self.clock_chaos
            && self.clock_epoch.is_none()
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
    #[serde(flatten, default)]
    pub perturbations: PerturbationConfig,
}

impl RunRecord {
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
    }

    /// Number of invalid/non-target runs (`total_runs() - valid_runs()`).
    pub fn invalid_runs(&self) -> usize {
        self.instrumentation_abort
            + self.environment_failure
            + self.harness_error
            + self.target_not_reached
    }

    /// Upper bound on failure probability at 95% confidence over `valid_runs()`,
    /// returning `None` if any target failure or harness error occurred, if `valid_runs() == 0`,
    /// or if `distinct_schedules == 0`.
    pub fn confidence_bound_95(&self, distinct_schedules: usize) -> Option<f64> {
        if self.target_failure == 0
            && self.harness_error == 0
            && self.valid_runs() > 0
            && distinct_schedules > 0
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

fn is_harness_error_failure(f: &FailureInfo) -> bool {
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

fn is_instrumentation_abort_failure(f: &FailureInfo) -> bool {
    matches!(
        f.kind.to_ascii_lowercase().as_str(),
        "instrumentation_abort"
            | "agent_abort"
            | "scheduler_abort"
            | "unmanaged_error"
            | "unmanaged"
            | "divergence"
    )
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
    let msg_lower = f.message.to_ascii_lowercase();
    PHRASES
        .iter()
        .any(|p| kind_lower.contains(p) || msg_lower.contains(p))
}

/// Classify a [`RunRecord`] into its canonical [`OutcomeClass`] using strict priority order:
/// 1. `HarnessError`
/// 2. `InstrumentationAbort` (explicit unmanaged/divergence/abort signals)
/// 3. `EnvironmentFailure` (exit 137, wall_timeout, infra/bind_collision signatures; excluding `port_leak`)
/// 4. `TargetNotReached` (`target_reached == Some(false)` or 0-tests-collected messages)
/// 5. `InstrumentationAbort` (remaining `RunStatus::Error`)
/// 6. `TargetPass` (`RunStatus::Pass`)
/// 7. `TargetFailure` (`Fail | Deadlock | Timeout`)
pub fn classify_outcome(record: &RunRecord) -> OutcomeClass {
    if record.status == RunStatus::HarnessError
        || (record.status == RunStatus::Error
            && record.failure.as_ref().is_some_and(is_harness_error_failure))
    {
        return OutcomeClass::HarnessError;
    }

    if record.status == RunStatus::UnmanagedError
        || record.status == RunStatus::Divergence
        || record
            .failure
            .as_ref()
            .is_some_and(is_instrumentation_abort_failure)
    {
        return OutcomeClass::InstrumentationAbort;
    }

    if !record.status.is_pass() && is_environment_failure(record) {
        return OutcomeClass::EnvironmentFailure;
    }

    if record.target_reached == Some(false)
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

    if record.status == RunStatus::Pass {
        return OutcomeClass::TargetPass;
    }

    OutcomeClass::TargetFailure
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
        };
        assert!(!rec.perturbations.is_default());

        let val: serde_json::Value = serde_json::to_value(&rec).unwrap();
        assert_eq!(val["clockChaos"], true);
        assert_eq!(val["clockEpoch"], "leap_day");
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

        for invalid in [
            OutcomeClass::InstrumentationAbort,
            OutcomeClass::EnvironmentFailure,
            OutcomeClass::HarnessError,
            OutcomeClass::TargetNotReached,
        ] {
            assert!(!invalid.is_valid_run());
        }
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
}
