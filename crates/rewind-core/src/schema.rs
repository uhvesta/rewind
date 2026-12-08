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
    Replay,
    Fork,
}

impl fmt::Display for StrategyKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StrategyKind::Pct => write!(f, "pct"),
            StrategyKind::Random => write!(f, "random"),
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

fn default_granularity() -> String {
    "full".to_string()
}

fn is_default_granularity(g: &str) -> bool {
    g.is_empty() || g == "full"
}

pub const DEFAULT_VIRTUAL_CPUS: u32 = 4;
pub const DEFAULT_TIMEZONE: &str = "UTC";
pub const DEFAULT_LOCALE: &str = "ROOT";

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

        let reserialized = serde_json::to_string(&rec).unwrap();
        assert!(!reserialized.contains("detectExternalIo"));
        assert!(!reserialized.contains("failOnExternalIo"));
        assert!(!reserialized.contains("faultInject"));
        assert!(!reserialized.contains("granularity"));
        assert!(reserialized.contains("\"virtualCpus\":4"));
        assert!(reserialized.contains("\"timezone\":\"UTC\""));
        assert!(reserialized.contains("\"locale\":\"ROOT\""));

        let mut rec_with_flags = rec;
        rec_with_flags.detect_external_io = true;
        rec_with_flags.fail_on_external_io = true;
        rec_with_flags.fault_inject = vec!["net-error".to_string(), "proc-latency".to_string()];

        let json_with_flags = serde_json::to_string(&rec_with_flags).unwrap();
        assert!(json_with_flags.contains("\"detectExternalIo\":true"));
        assert!(json_with_flags.contains("\"failOnExternalIo\":true"));
        assert!(json_with_flags.contains("\"faultInject\":[\"net-error\",\"proc-latency\"]"));

        let roundtrip: RunRecord = serde_json::from_str(&json_with_flags).unwrap();
        assert!(roundtrip.detect_external_io);
        assert!(roundtrip.fail_on_external_io);
        assert_eq!(
            roundtrip.fault_inject,
            vec!["net-error".to_string(), "proc-latency".to_string()]
        );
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

        let cfg: WorkerConfig = serde_json::from_str(v1_cfg).unwrap();
        assert!(!cfg.detect_external_io);
        assert!(!cfg.fail_on_external_io);
        assert!(cfg.fault_inject.is_empty());
        assert_eq!(cfg.granularity, "full");
        assert_eq!(cfg.virtual_cpus, 4);
        assert_eq!(cfg.timezone, "UTC");
        assert_eq!(cfg.locale, "ROOT");
    }
}
