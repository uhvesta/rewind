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
}

impl RunStatus {
    pub fn is_pass(self) -> bool {
        matches!(self, RunStatus::Pass)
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
    }
}

fn default_granularity() -> String {
    "full".to_string()
}

fn is_default_granularity(g: &str) -> bool {
    g.is_empty() || g == "full"
}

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
}

impl WorkerResult {
    pub fn is_replayable(&self) -> bool {
        self.replayable.unwrap_or(true)
    }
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
        assert!(rec.is_replayable());

        let reserialized = serde_json::to_string(&rec).unwrap();
        assert!(!reserialized.contains("detectExternalIo"));
        assert!(!reserialized.contains("failOnExternalIo"));
        assert!(!reserialized.contains("faultInject"));
        assert!(!reserialized.contains("granularity"));
        assert!(!reserialized.contains("replayable"));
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

        let decoded: RunRecord = serde_json::from_value(val).unwrap();
        assert_eq!(decoded.perturbations, rec.perturbations);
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
        assert!(res.is_replayable());

        let default_json = serde_json::to_string(&res).unwrap();
        for omitted in [
            "firstConcurrentStep",
            "lastConcurrentStep",
            "hadUnmanaged",
            "hadExternalIo",
            "replayable",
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
        assert!(!res.is_replayable());

        let val = serde_json::to_value(&res).unwrap();
        assert_eq!(val["firstConcurrentStep"], 3);
        assert_eq!(val["lastConcurrentStep"], 11);
        assert_eq!(val["hadUnmanaged"], true);
        assert_eq!(val["hadExternalIo"], true);
        assert_eq!(val["replayable"], false);

        let roundtrip: WorkerResult = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip.first_concurrent_step, Some(3));
        assert_eq!(roundtrip.last_concurrent_step, Some(11));
        assert!(roundtrip.had_unmanaged);
        assert!(roundtrip.had_external_io);
        assert_eq!(roundtrip.replayable, Some(false));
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
}
