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
