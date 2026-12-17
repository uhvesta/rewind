use crate::cache::{
    admit_pass, compute_cache_key, is_no_cache_env, CacheKeyInput, PassEvidence, ResultCache,
};
use crate::events::{
    compute_event_hash, find_replay_divergence, read_and_validate_events,
    schedule_divergence_iter,
};
use crate::prng::{SplitMix64, SCRUB_ENV_SALT};
use crate::schedule::Schedule;
use crate::schema::{
    classify_outcome, looks_like_harness_bootstrap_failure, CanonicalEvent, ClockEpoch,
    DivergenceInfo, EventKind, FailureInfo, OutcomeBreakdown, OutcomeClass, PerturbationConfig,
    RunRecord, RunStatus, RuntimeKind, StrategyKind, WorkerConfig, WorkerResult,
    CLI_PROTOCOL_VERSION, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
    DEFAULT_WALL_TIMEOUT_MS,
};
use crate::store::RunStore;
use anyhow::{Context, Result};
use chrono::Utc;
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Instant;

pub use crate::fork_sweep::{execute_fork_sweep, ForkSweepConfig, ForkSweepResult};
pub use crate::warm_worker::{
    WarmWorkerClient, WarmWorkerPool, WarmWorkerPoolConfig, WarmWorkerRequest, WarmWorkerStats,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunMode {
    Check,
    Replay {
        parent_run_id: String,
        parent_dir: PathBuf,
    },
    Fork {
        parent_run_id: String,
        parent_dir: PathBuf,
        from_step: u64,
    },
}

pub const DEFAULT_PORT_RANGE_BASE: u16 = 20_000;
pub const DEFAULT_PORT_RANGE_SIZE: u16 = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortRange {
    pub start: u16,
    pub end: u16,
}

fn validate_port_range_params(base: Option<u16>, size: Option<u16>) -> Result<(u16, u16, usize)> {
    let base = base.unwrap_or(DEFAULT_PORT_RANGE_BASE);
    let size = size.unwrap_or(DEFAULT_PORT_RANGE_SIZE);
    if size < 1 {
        anyhow::bail!("--port-range-size must be >= 1");
    }
    let max_end = base as u32 + size as u32 - 1;
    if max_end > u16::MAX as u32 {
        anyhow::bail!(
            "port range {base}..={max_end} exceeds maximum TCP port {}",
            u16::MAX
        );
    }
    let total_ports = (u16::MAX as u32 - base as u32) + 1;
    let num_blocks = (total_ports / (size as u32)).max(1) as usize;
    Ok((base, size, num_blocks))
}

fn port_range_for_block(base: u16, size: u16, num_blocks: usize, block_idx: usize) -> PortRange {
    let idx = block_idx % num_blocks;
    let start = base as u32 + (idx as u32) * (size as u32);
    let end = start + (size as u32) - 1;
    PortRange {
        start: start as u16,
        end: end as u16,
    }
}

pub fn compute_port_range_for_attempt(
    base: Option<u16>,
    size: Option<u16>,
    block_idx: usize,
) -> Result<PortRange> {
    let (base, size, num_blocks) = validate_port_range_params(base, size)?;
    Ok(port_range_for_block(base, size, num_blocks, block_idx))
}

struct PortRangeAllocatorState {
    in_use: HashSet<usize>,
    cursor: usize,
}

pub struct PortRangeAllocator {
    base: u16,
    size: u16,
    num_blocks: usize,
    state: Mutex<PortRangeAllocatorState>,
    cv: std::sync::Condvar,
}

impl PortRangeAllocator {
    pub fn new(base: Option<u16>, size: Option<u16>) -> Result<Self> {
        let (base, size, num_blocks) = validate_port_range_params(base, size)?;
        Ok(Self {
            base,
            size,
            num_blocks,
            state: Mutex::new(PortRangeAllocatorState {
                in_use: HashSet::new(),
                cursor: 0,
            }),
            cv: std::sync::Condvar::new(),
        })
    }

    pub fn num_blocks(&self) -> usize {
        self.num_blocks
    }

    fn acquire_internal(&self, exclude_block: Option<usize>) -> PortRangeLease<'_> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let block_idx = loop {
            let mut chosen = None;
            for offset in 0..self.num_blocks {
                let idx = (guard.cursor + offset) % self.num_blocks;
                if Some(idx) == exclude_block && self.num_blocks > 1 {
                    continue;
                }
                if !guard.in_use.contains(&idx) {
                    chosen = Some(idx);
                    break;
                }
            }
            if let Some(idx) = chosen {
                break idx;
            }
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        };
        guard.in_use.insert(block_idx);
        guard.cursor = (block_idx + 1) % self.num_blocks;
        let range = port_range_for_block(self.base, self.size, self.num_blocks, block_idx);
        PortRangeLease {
            allocator: self,
            block_idx,
            range,
        }
    }

    pub fn acquire(&self) -> PortRangeLease<'_> {
        self.acquire_internal(None)
    }

    pub fn acquire_shifted(&self, exclude_block: usize) -> PortRangeLease<'_> {
        self.acquire_internal(Some(exclude_block))
    }

    fn release_block(&self, block_idx: usize) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_use.remove(&block_idx);
        self.cv.notify_all();
    }
}

pub struct PortRangeLease<'a> {
    allocator: &'a PortRangeAllocator,
    block_idx: usize,
    range: PortRange,
}

impl PortRangeLease<'_> {
    pub fn range(&self) -> PortRange {
        self.range
    }

    pub fn block_idx(&self) -> usize {
        self.block_idx
    }
}

impl Drop for PortRangeLease<'_> {
    fn drop(&mut self) {
        self.allocator.release_block(self.block_idx);
    }
}

pub fn is_bind_collision_outcome(rec: &RunRecord) -> bool {
    if classify_outcome(rec) != OutcomeClass::EnvironmentFailure {
        return false;
    }
    let Some(f) = rec.failure.as_ref() else {
        return false;
    };
    if f.kind.eq_ignore_ascii_case("port_leak") {
        return false;
    }
    if f.kind.eq_ignore_ascii_case("bind_collision") {
        return true;
    }
    let combined = format!("{}: {}", f.kind, f.message);
    let matches = crate::log_signatures::classify_failure_signatures(
        &[("failure", &combined)],
        Path::new("."),
    );
    matches.iter().any(|m| m.id == "bind_collision")
}

pub fn validate_netns_support() -> Result<()> {
    #[cfg(not(target_os = "linux"))]
    {
        anyhow::bail!(
            "--netns is only supported on Linux (detected OS: {}); use --port-isolation on this platform",
            std::env::consts::OS
        );
    }
    #[cfg(target_os = "linux")]
    {
        let output = Command::new("unshare")
            .args(["-rn", "true"])
            .output()
            .map_err(|e| {
                anyhow::anyhow!(
                    "--netns requires 'unshare' on Linux, but failed to execute 'unshare -rn true': {e}; use --port-isolation instead"
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            };
            anyhow::bail!(
                "--netns failed 'unshare -rn true' ({detail}); unprivileged user/network namespaces may be disabled—use --port-isolation instead"
            );
        }
        Ok(())
    }
}

pub const LAUNCH_POLICY_FILENAME: &str = "launch_policy.json";

/// Environment variables parsed by HotSpot/JVM for extra options (`-javaagent:`, `-agentpath:`,
/// `-Xbootclasspath*`, `@argfile`) when inherited (i.e. when `--scrub-env` is not active).
pub const JVM_TOOL_OPTIONS_ENV_KEYS: &[&str] = &[
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
];

/// Ambient environment variables that alter scheduler/clock/timing behavior inside workers when
/// inherited (i.e. when `--scrub-env` is not active).
pub const AMBIENT_EXECUTION_OVERRIDE_KEYS: &[&str] = &[
    "REWIND_CLOCK_CHAOS",
    "REWIND_CLOCK_EPOCH",
    "REWIND_CLOCK_EPOCH_MS",
    "REWIND_CLOCK_EPOCH_NS",
    "REWIND_CLOCK_EPOCH_PRESET",
    "REWIND_SLEEP_JITTER_PCT",
    "REWIND_SLEEP_SCALE",
    "REWIND_SLEEP_SCALE_FACTOR",
    "REWIND_SLEEP_SCALE_SITE",
    "REWIND_SLEEP_SITE",
    "REWIND_STEP_COST_NS",
    "REWIND_VIRTUAL_EPOCH_MS",
    "REWIND_QUEUE_DELAY_MAX_MS",
    "REWIND_QUEUE_DELAY_MS",
    "REWIND_QUEUE_DELAY_SEED",
];

fn non_empty_env_var(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_var_truthy(key: &str) -> bool {
    non_empty_env_var(key).is_some_and(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Sorted list of active ambient execution-override `(key, value)` pairs inherited by the worker
/// when `scrub_env` is disabled. Returns empty when `--scrub-env` clears ambient `REWIND_*` vars.
pub fn ambient_execution_override_entries(req: &RunRequest) -> Vec<(String, String)> {
    if req.perturbations.scrub_env {
        return Vec::new();
    }
    let mut entries = Vec::new();
    for &key in AMBIENT_EXECUTION_OVERRIDE_KEYS {
        if let Some(val) = non_empty_env_var(key) {
            entries.push((key.to_string(), val));
        }
    }
    entries.sort();
    entries
}

fn parse_ambient_epoch_ms(key: &str) -> Option<i64> {
    non_empty_env_var(key)?.parse::<i64>().ok()
}

fn parse_ambient_epoch_ns_as_ms(key: &str) -> Option<i64> {
    let ns = non_empty_env_var(key)?.parse::<i128>().ok()?;
    Some(ns.div_euclid(1_000_000) as i64)
}

/// Resolve supported ambient execution overrides (clock epoch/preset/chaos, sleep scale/site,
/// sleep jitter, step cost, queue delay) into `req.perturbations` when `scrub_env` is off and the
/// corresponding request field is unset.
pub fn resolve_ambient_execution_overrides(req: &RunRequest) -> RunRequest {
    if req.perturbations.scrub_env {
        return req.clone();
    }
    let mut out = req.clone();
    if !out.perturbations.clock_chaos && env_var_truthy("REWIND_CLOCK_CHAOS") {
        out.perturbations.clock_chaos = true;
    }
    if out.perturbations.clock_epoch.is_none() {
        out.perturbations.clock_epoch = non_empty_env_var("REWIND_CLOCK_EPOCH_PRESET")
            .or_else(|| non_empty_env_var("REWIND_CLOCK_EPOCH"))
            .and_then(|s| ClockEpoch::from_str_name(&s));
    }
    if out.perturbations.clock_epoch_ms.is_none() {
        out.perturbations.clock_epoch_ms = match out.runtime {
            RuntimeKind::Python => parse_ambient_epoch_ns_as_ms("REWIND_CLOCK_EPOCH_NS")
                .or_else(|| parse_ambient_epoch_ms("REWIND_CLOCK_EPOCH_MS"))
                .or_else(|| parse_ambient_epoch_ms("REWIND_VIRTUAL_EPOCH_MS")),
            RuntimeKind::Jvm => parse_ambient_epoch_ms("REWIND_CLOCK_EPOCH_MS")
                .or_else(|| parse_ambient_epoch_ms("REWIND_VIRTUAL_EPOCH_MS"))
                .or_else(|| parse_ambient_epoch_ns_as_ms("REWIND_CLOCK_EPOCH_NS")),
        };
    }
    if out.perturbations.sleep_scale_factor.is_none() {
        out.perturbations.sleep_scale_factor = non_empty_env_var("REWIND_SLEEP_SCALE_FACTOR")
            .or_else(|| non_empty_env_var("REWIND_SLEEP_SCALE"));
    }
    if out.perturbations.sleep_scale_site.is_none() {
        out.perturbations.sleep_scale_site = non_empty_env_var("REWIND_SLEEP_SCALE_SITE")
            .or_else(|| non_empty_env_var("REWIND_SLEEP_SITE"));
    }
    if out.perturbations.sleep_jitter_pct.is_none() {
        out.perturbations.sleep_jitter_pct =
            non_empty_env_var("REWIND_SLEEP_JITTER_PCT").and_then(|v| v.parse::<u32>().ok());
    }
    if out.perturbations.step_cost_ns.is_none() {
        out.perturbations.step_cost_ns =
            non_empty_env_var("REWIND_STEP_COST_NS").and_then(|v| v.parse::<u64>().ok());
    }
    if out.perturbations.queue_delay_max_ms.is_none() {
        out.perturbations.queue_delay_max_ms = non_empty_env_var("REWIND_QUEUE_DELAY_MAX_MS")
            .or_else(|| non_empty_env_var("REWIND_QUEUE_DELAY_MS"))
            .and_then(|v| v.parse::<u64>().ok());
    }
    out
}

/// Launch and calibration policy recovered from a recorded [`RunRecord`], optional
/// `launch_policy.json`, and optional `.worker_config.json`, shared across prove, replay, fork,
/// confirm, and verification.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RecordedLaunchPolicy {
    pub target_kind: Option<String>,
    pub preempt_on: Option<String>,
    pub unmanaged_block_ms: Option<u64>,
    pub conflict_sites: Vec<String>,
    pub pct_horizon: Option<u64>,
    pub first_concurrent_step: Option<u64>,
    pub last_concurrent_step: Option<u64>,
    pub clock_epoch_ms: Option<i64>,
    pub port_isolation: bool,
    pub port_range_base: Option<u16>,
    pub port_range_size: Option<u16>,
    pub netns: bool,
    pub no_warm_pool: bool,
    pub empty_home: bool,
    pub empty_path: bool,
}

#[cfg(any(target_os = "linux", test))]
const NETNS_UNSHARE_SH_SCRIPT: &str =
    "ip link set lo up 2>/dev/null || ifconfig lo up 2>/dev/null || true; exec \"$@\"";

/// Wrap `worker_cmd` inside `unshare -rn sh -c <script> _ <program> <args...>` for Linux
/// network-namespace isolation.
#[cfg(target_os = "linux")]
pub(crate) fn wrap_worker_command_for_netns(worker_cmd: &mut WorkerCommand) {
    let mut wrapped_args = vec![
        "-rn".to_string(),
        "sh".to_string(),
        "-c".to_string(),
        NETNS_UNSHARE_SH_SCRIPT.to_string(),
        "_".to_string(),
        worker_cmd.program.clone(),
    ];
    wrapped_args.extend(worker_cmd.args.iter().cloned());
    worker_cmd.program = "unshare".to_string();
    worker_cmd.args = wrapped_args;
}

/// Strip a recorded `unshare -rn sh -c <script> _` (or `unshare -rn <prog> ...`) wrapper from
/// `RunRecord::command`, returning `(inner_command, netns_was_present)`.
pub fn strip_netns_command_wrapper(command: &[String]) -> (&[String], bool) {
    let Some(first) = command.first() else {
        return (command, false);
    };
    let is_unshare = first == "unshare"
        || Path::new(first)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "unshare");
    if is_unshare && command.get(1).map(String::as_str) == Some("-rn") {
        if command.get(2).map(String::as_str) == Some("sh")
            && command.get(3).map(String::as_str) == Some("-c")
        {
            if matches!(command.get(5).map(String::as_str), Some("_" | "--")) {
                return (&command[6..], true);
            }
            return (&[], true);
        }
        return (&command[2..], true);
    }
    (command, false)
}

/// Load launch policy (`target_kind`, `preempt_on`, `netns`, `port_isolation`, `conflict_sites`,
/// calibration) from `parent` and its run directory's `.worker_config.json` (if still present).
pub fn load_recorded_launch_policy(
    parent: &RunRecord,
    parent_dir: Option<&Path>,
) -> RecordedLaunchPolicy {
    let cal = &parent.perturbations.calibration;
    let (_, netns) = strip_netns_command_wrapper(&parent.command);
    let mut policy = RecordedLaunchPolicy {
        target_kind: parent
            .target_kind()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        preempt_on: parent
            .preempt_on()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        unmanaged_block_ms: None,
        conflict_sites: Vec::new(),
        pct_horizon: cal.pct_horizon,
        first_concurrent_step: cal.first_concurrent_step,
        last_concurrent_step: cal.last_concurrent_step,
        clock_epoch_ms: parent.perturbations.clock_epoch_ms,
        port_isolation: false,
        port_range_base: None,
        port_range_size: None,
        netns,
        no_warm_pool: netns,
        empty_home: false,
        empty_path: false,
    };
    if let Some(dir) = parent_dir {
        if let Ok(raw_lp) = fs::read_to_string(dir.join(LAUNCH_POLICY_FILENAME)) {
            if let Ok(lp) = serde_json::from_str::<RecordedLaunchPolicy>(&raw_lp) {
                if policy.target_kind.is_none() {
                    policy.target_kind = lp
                        .target_kind
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                if policy.preempt_on.is_none() {
                    policy.preempt_on = lp
                        .preempt_on
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                if lp.unmanaged_block_ms.is_some_and(|ms| ms > 0) {
                    policy.unmanaged_block_ms = lp.unmanaged_block_ms;
                }
                if !lp.conflict_sites.is_empty() {
                    policy.conflict_sites = lp.conflict_sites;
                }
                if lp.pct_horizon.is_some() {
                    policy.pct_horizon = lp.pct_horizon;
                }
                if lp.first_concurrent_step.is_some() {
                    policy.first_concurrent_step = lp.first_concurrent_step;
                }
                if lp.last_concurrent_step.is_some() {
                    policy.last_concurrent_step = lp.last_concurrent_step;
                }
                if policy.clock_epoch_ms.is_none() {
                    policy.clock_epoch_ms = lp.clock_epoch_ms;
                }
                if lp.port_isolation {
                    policy.port_isolation = true;
                }
                if lp.port_range_base.is_some() {
                    policy.port_range_base = lp.port_range_base;
                }
                if lp.port_range_size.is_some() {
                    policy.port_range_size = lp.port_range_size;
                }
                if lp.netns {
                    policy.netns = true;
                    policy.no_warm_pool = true;
                }
                if lp.empty_home {
                    policy.empty_home = true;
                    policy.no_warm_pool = true;
                }
                if lp.empty_path {
                    policy.empty_path = true;
                    policy.no_warm_pool = true;
                }
                if lp.no_warm_pool {
                    policy.no_warm_pool = true;
                }
            }
        }
        if let Ok(raw) = fs::read_to_string(dir.join(".worker_config.json")) {
            if policy.clock_epoch_ms.is_none() {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    policy.clock_epoch_ms = val.get("clockEpochMs").and_then(|c| c.as_i64());
                }
            }
            if let Ok(wc) = serde_json::from_str::<WorkerConfig>(&raw) {
                if policy.target_kind.is_none() && !wc.target_kind.trim().is_empty() {
                    policy.target_kind = Some(wc.target_kind.trim().to_string());
                }
                if policy.preempt_on.is_none() && !wc.preempt_on.trim().is_empty() {
                    policy.preempt_on = Some(wc.preempt_on.trim().to_string());
                }
                if wc.unmanaged_block_ms > 0 {
                    policy.unmanaged_block_ms = Some(wc.unmanaged_block_ms);
                }
                if !wc.conflict_sites.is_empty() {
                    policy.conflict_sites = wc.conflict_sites;
                }
                if wc.pct_horizon.is_some() {
                    policy.pct_horizon = wc.pct_horizon;
                }
                if wc.first_concurrent_step.is_some() {
                    policy.first_concurrent_step = wc.first_concurrent_step;
                }
                if wc.last_concurrent_step.is_some() {
                    policy.last_concurrent_step = wc.last_concurrent_step;
                }
                if wc.port_isolation {
                    policy.port_isolation = true;
                }
                if let (Some(start), Some(end)) = (wc.port_range_start, wc.port_range_end) {
                    if end >= start {
                        policy.port_range_base = Some(start);
                        policy.port_range_size = Some(end.saturating_sub(start).saturating_add(1));
                    }
                }
            }
        }
    }
    policy
}

#[derive(Clone, Debug)]
pub struct RunRequest {
    pub runtime: RuntimeKind,
    pub target: String,
    pub mode: RunMode,
    pub strategy: StrategyKind,
    pub seed: u64,
    pub depth: u32,
    pub max_steps: u64,
    pub timeout_virtual_ns: u64,
    pub debug: bool,
    pub inputs_hash: String,
    pub runtime_version: String,
    pub unmanaged_block_ms: u64,
    pub target_kind: String,
    pub preempt_on: String,
    pub detect_external_io: bool,
    pub fail_on_external_io: bool,
    pub fault_inject: Vec<String>,
    pub granularity: String,
    pub virtual_cpus: u32,
    pub timezone: String,
    pub locale: String,
    pub perturbations: PerturbationConfig,
    pub pct_horizon: Option<u64>,
    pub conflict_sites: Vec<String>,
    pub first_concurrent_step: Option<u64>,
    pub last_concurrent_step: Option<u64>,
    pub pass_fast: bool,
    pub no_cache: bool,
    pub wall_timeout_ms: u64,
    pub forced_step: Option<u64>,
    pub forced_tid: Option<u32>,
    pub record_branch_points: bool,
    pub port_isolation: bool,
    pub port_range_base: Option<u16>,
    pub port_range_size: Option<u16>,
    pub netns: bool,
    pub snapshot: crate::snapshot::SnapshotRunConfig,
    pub no_warm_pool: bool,
}

/// Parse a wall-clock timeout string as milliseconds (`"5000"`) or duration (`ns`/`us`/`ms`/`s`/`m`/`h`).
/// Rejects empty, invalid, or zero values.
pub fn parse_wall_timeout_ms_str(input: &str) -> Option<u64> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }

    let split_idx = s
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(s.len());
    let (num_str, unit) = s.split_at(split_idx);
    if num_str.is_empty() {
        return None;
    }
    let val: u64 = num_str.parse().ok()?;
    if val == 0 {
        return None;
    }

    match unit.trim().to_ascii_lowercase().as_str() {
        "" | "ms" => Some(val),
        "ns" => Some((val / 1_000_000).max(1)),
        "us" => Some((val / 1_000).max(1)),
        "s" => Some(val.saturating_mul(1_000)),
        "m" => Some(val.saturating_mul(60_000)),
        "h" => Some(val.saturating_mul(3_600_000)),
        _ => None,
    }
}

/// Read `REWIND_WALL_TIMEOUT_MS` from the environment, falling back to `DEFAULT_WALL_TIMEOUT_MS`.
pub fn wall_timeout_ms_from_env() -> u64 {
    std::env::var("REWIND_WALL_TIMEOUT_MS")
        .ok()
        .and_then(|v| parse_wall_timeout_ms_str(&v))
        .unwrap_or(DEFAULT_WALL_TIMEOUT_MS)
}

/// Return `configured_ms` if `> 0`, otherwise read from `REWIND_WALL_TIMEOUT_MS` / default.
pub fn effective_wall_timeout_ms(configured_ms: u64) -> u64 {
    if configured_ms > 0 {
        configured_ms
    } else {
        wall_timeout_ms_from_env()
    }
}

/// Outcome of waiting for a child process with a wall-clock timeout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitOutcome {
    Exited(std::process::ExitStatus),
    TimedOut,
}

/// Outcome of waiting for a child process with cancellation signal polling.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancelWaitOutcome {
    Exited(std::process::ExitStatus),
    Cancelled(i32),
}

/// F-RTSOUND-18: process-group helpers for [`ChildKillGuard`] (no libc dependency in this crate).
#[cfg(unix)]
mod child_group {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
        fn getpgid(pid: i32) -> i32;
        fn getpgrp() -> i32;
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        fn waitid(idtype: u32, id: u32, infop: *mut SigInfoBuf, options: i32) -> i32;
    }

    /// Room for any platform's `siginfo_t` (Linux 128 bytes, macOS 104), suitably aligned.
    #[repr(C, align(8))]
    pub(super) struct SigInfoBuf([i32; 64]);

    /// Whether `pid` (an unreaped child) leads its own process group, distinct from ours.
    pub(super) fn leads_own_group(pid: u32) -> bool {
        let pid = pid as i32;
        pid > 1 && unsafe { getpgid(pid) } == pid && unsafe { getpgrp() } != pid
    }

    /// Send `sig` to the process group `pid` leads. Never our own group.
    pub(super) fn signal_group(pid: u32, sig: i32) {
        let pid = pid as i32;
        if pid > 1 && unsafe { getpgrp() } != pid {
            unsafe {
                kill(-pid, sig);
            }
        }
    }

    /// SIGKILL the process group `pid` leads. Never our own group.
    pub(super) fn kill_group(pid: u32) {
        signal_group(pid, 9);
    }

    /// Whether the child `pid` has exited, WITHOUT reaping it (`WNOWAIT`): while unreaped, its pid and so its
    /// group id stay reserved. `None` where unsupported or on error.
    pub(super) fn exited_unreaped(pid: u32) -> Option<bool> {
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        {
            const P_PID: u32 = 1;
            const WNOHANG: i32 = 1;
            const WEXITED: i32 = 4;
            #[cfg(target_os = "macos")]
            const WNOWAIT: i32 = 0x20;
            #[cfg(not(target_os = "macos"))]
            const WNOWAIT: i32 = 0x0100_0000;
            let mut info = SigInfoBuf([0; 64]);
            let rc = unsafe { waitid(P_PID, pid, &mut info, WEXITED | WNOHANG | WNOWAIT) };
            if rc != 0 {
                return None;
            }
            // The buffer was zeroed: si_signo (first field everywhere) is SIGCHLD only if the child exited.
            Some(info.0[0] != 0)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            let _ = pid;
            None
        }
    }

    /// Block until `pid` has exited WITHOUT reaping it (`WNOWAIT`), returning `Some(true)` on
    /// exit, `Some(false)` if interrupted while `pid` is still running (`EINTR`), or `None`
    /// where unsupported / on error.
    pub(super) fn wait_exited_unreaped(pid: u32) -> Option<bool> {
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
        {
            const P_PID: u32 = 1;
            const WEXITED: i32 = 4;
            #[cfg(target_os = "macos")]
            const WNOWAIT: i32 = 0x20;
            #[cfg(not(target_os = "macos"))]
            const WNOWAIT: i32 = 0x0100_0000;
            let mut info = SigInfoBuf([0; 64]);
            let rc = unsafe { waitid(P_PID, pid, &mut info, WEXITED | WNOWAIT) };
            if rc == 0 {
                return Some(info.0[0] != 0);
            }
            match exited_unreaped(pid) {
                Some(false) => Some(false),
                Some(true) => Some(true),
                None => None,
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
        {
            let _ = pid;
            None
        }
    }
}

#[cfg(unix)]
mod signal_cancel {
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::Mutex;

    const SIGINT_NUM: i32 = 2;
    const SIGTERM_NUM: i32 = 15;
    const SIG_IGN_VAL: usize = 1;
    const SIG_ERR_VAL: usize = usize::MAX;

    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }

    static CANCEL_SIGNAL: AtomicI32 = AtomicI32::new(0);

    #[derive(Default)]
    struct InstalledHandlers {
        refcount: usize,
        prev_sigint: Option<usize>,
        prev_sigterm: Option<usize>,
    }

    static INSTALL_STATE: Mutex<InstalledHandlers> = Mutex::new(InstalledHandlers {
        refcount: 0,
        prev_sigint: None,
        prev_sigterm: None,
    });

    extern "C" fn handle_cancel_signal(sig: i32) {
        let _ = CANCEL_SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    }

    fn install_one(sig: i32) -> Option<usize> {
        let handler = handle_cancel_signal as *const () as usize;
        let prev = unsafe { signal(sig, handler) };
        if prev == SIG_ERR_VAL {
            return None;
        }
        if prev == SIG_IGN_VAL {
            unsafe {
                let _ = signal(sig, SIG_IGN_VAL);
            }
            return None;
        }
        Some(prev)
    }

    /// Refcounted guard installing `SIGINT`/`SIGTERM` cancellation handlers and restoring
    /// the prior handlers on last drop (preserving pre-existing `SIG_IGN`).
    pub struct SignalCancelGuard {
        _private: (),
    }

    impl SignalCancelGuard {
        pub fn install() -> Self {
            let mut state = INSTALL_STATE.lock().unwrap_or_else(|e| e.into_inner());
            if state.refcount == 0 {
                CANCEL_SIGNAL.store(0, Ordering::SeqCst);
                state.prev_sigint = install_one(SIGINT_NUM);
                state.prev_sigterm = install_one(SIGTERM_NUM);
            }
            state.refcount += 1;
            Self { _private: () }
        }

        pub fn triggered_signal() -> Option<i32> {
            let sig = CANCEL_SIGNAL.load(Ordering::SeqCst);
            (sig != 0).then_some(sig)
        }
    }

    impl Drop for SignalCancelGuard {
        fn drop(&mut self) {
            let mut state = INSTALL_STATE.lock().unwrap_or_else(|e| e.into_inner());
            state.refcount = state.refcount.saturating_sub(1);
            if state.refcount == 0 {
                if let Some(prev) = state.prev_sigint.take() {
                    unsafe {
                        let _ = signal(SIGINT_NUM, prev);
                    }
                }
                if let Some(prev) = state.prev_sigterm.take() {
                    unsafe {
                        let _ = signal(SIGTERM_NUM, prev);
                    }
                }
            }
        }
    }
}

#[cfg(not(unix))]
mod signal_cancel {
    pub struct SignalCancelGuard {
        _private: (),
    }

    impl SignalCancelGuard {
        pub fn install() -> Self {
            Self { _private: () }
        }

        pub fn triggered_signal() -> Option<i32> {
            None
        }
    }
}

pub use signal_cancel::SignalCancelGuard;

/// RAII guard that keeps a child's piped stdin open and kills + reaps the child on drop or timeout.
pub struct ChildKillGuard {
    child: Option<std::process::Child>,
    stdin: Option<std::process::ChildStdin>,
    exit_notify: Option<std::sync::Arc<(Mutex<bool>, std::sync::Condvar)>>,
    /// F-RTSOUND-18: the child leads its own process group (`process_group(0)`). Its group is SIGKILLed
    /// before the leader is reaped (also when the leader exited on its own), so no descendant outlives it.
    group_leader: bool,
    /// The leader has been reaped: its id may be reused, never signal the group again.
    leader_reaped: bool,
}

impl ChildKillGuard {
    /// Wrap a spawned `Child`, taking ownership of its piped `stdin` while keeping it open. Whether the child
    /// leads its own process group is detected here (spawn returns after the child's `setpgid`).
    pub fn from_child(mut child: std::process::Child) -> Self {
        let stdin = child.stdin.take();
        #[cfg(unix)]
        let group_leader = child_group::leads_own_group(child.id());
        #[cfg(not(unix))]
        let group_leader = false;
        Self {
            child: Some(child),
            stdin,
            exit_notify: None,
            group_leader,
            leader_reaped: false,
        }
    }

    /// Like [`Self::from_child`] for a child the caller spawned with `process_group(0)`: the group is signalled
    /// even if the leader already exited (macOS `getpgid` fails on an unreaped zombie).
    pub fn from_group_leader(child: std::process::Child) -> Self {
        let mut guard = Self::from_child(child);
        guard.group_leader = cfg!(unix);
        guard
    }

    /// Attach a background watcher draining `reader` until EOF so `wait_with_timeout` wakes
    /// immediately when the child closes the pipe on exit.
    pub fn attach_exit_pipe_watcher<R: std::io::Read + Send + 'static>(&mut self, mut reader: R) {
        let notify = std::sync::Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        self.exit_notify = Some(std::sync::Arc::clone(&notify));
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
            }
            let (lock, cvar) = &*notify;
            if let Ok(mut exited) = lock.lock() {
                *exited = true;
                cvar.notify_all();
            }
        });
    }

    pub(crate) fn has_child(&self) -> bool {
        self.child.is_some()
    }

    pub fn stdin_mut(&mut self) -> Option<&mut std::process::ChildStdin> {
        self.stdin.as_mut()
    }

    pub fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    pub fn signal_group(&self, sig: i32) {
        #[cfg(unix)]
        if self.group_leader && !self.leader_reaped {
            if let Some(child) = self.child.as_ref() {
                child_group::signal_group(child.id(), sig);
            }
        }
        #[cfg(not(unix))]
        let _ = sig;
    }

    /// Wait for the child to exit while polling `poll_cancel()`. When `poll_cancel()` returns
    /// `Some(sig)`, forwards `sig` to the child process group, waits briefly for graceful exit,
    /// then kills and reaps any remaining group members before returning `Cancelled(sig)`.
    pub fn wait_with_cancel<F>(&mut self, mut poll_cancel: F) -> Result<CancelWaitOutcome>
    where
        F: FnMut() -> Option<i32>,
    {
        if self.child.is_none() {
            anyhow::bail!("child process handle is absent");
        }
        const BACKOFF_US: [u64; 4] = [100, 500, 2_000, 10_000];
        let mut step = 0usize;
        loop {
            if let Some(sig) = poll_cancel() {
                self.signal_group(sig);
                let grace_deadline = Instant::now() + std::time::Duration::from_millis(50);
                while Instant::now() < grace_deadline {
                    if matches!(self.try_wait(), Ok(Some(_))) {
                        self.kill_and_reap();
                        return Ok(CancelWaitOutcome::Cancelled(sig));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                self.kill_and_reap();
                return Ok(CancelWaitOutcome::Cancelled(sig));
            }
            if let Some(status) = self.try_wait()? {
                return Ok(CancelWaitOutcome::Exited(status));
            }
            std::thread::sleep(std::time::Duration::from_micros(BACKOFF_US[step]));
            if step + 1 < BACKOFF_US.len() {
                step += 1;
            }
        }
    }

    pub fn kill_and_reap(&mut self) {
        self.close_stdin();
        if let Some(mut child) = self.child.take() {
            // F-RTSOUND-18: signal the group whether or not the leader is still running. Not reaped yet (alive or
            // a zombie), the leader keeps its pid and group id reserved, so kill(-pid) reaches exactly its group.
            #[cfg(unix)]
            if self.group_leader && !self.leader_reaped {
                child_group::kill_group(child.id());
            }
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            self.leader_reaped = true;
        }
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        // F-RTSOUND-18: every reap goes through here or kill_and_reap. For a group leader, look first without
        // reaping; once it has exited, kill its group while the leader's id is still reserved, then reap.
        #[cfg(unix)]
        let mut signal_after_reap = false;
        #[cfg(unix)]
        if self.group_leader && !self.leader_reaped {
            if let Some(child) = self.child.as_ref() {
                match child_group::exited_unreaped(child.id()) {
                    Some(false) => return Ok(None),
                    Some(true) => child_group::kill_group(child.id()),
                    // No WNOWAIT here: kill right after the reap (the group id stays reserved while members live).
                    None => signal_after_reap = true,
                }
            }
        }
        match self.child.as_mut() {
            Some(child) => {
                let status = child.try_wait()?;
                #[cfg(unix)]
                if status.is_some() && !self.leader_reaped {
                    if signal_after_reap {
                        child_group::kill_group(child.id());
                    }
                    self.leader_reaped = true;
                }
                Ok(status)
            }
            None => Ok(None),
        }
    }

    /// Wait for the child leader to exit (without a timeout), kill its process group before
    /// reaping when `group_leader` is true, and return its `ExitStatus`.
    pub fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let Some(child) = self.child.as_mut() else {
            return Err(std::io::Error::other("child process handle is absent"));
        };
        let pid = child.id();
        #[cfg(unix)]
        let mut killed_before_reap = false;
        #[cfg(unix)]
        if self.group_leader && !self.leader_reaped {
            loop {
                match child_group::wait_exited_unreaped(pid) {
                    Some(true) => {
                        child_group::kill_group(pid);
                        killed_before_reap = true;
                        break;
                    }
                    Some(false) => continue,
                    None => break,
                }
            }
        }
        let status = child.wait()?;
        #[cfg(unix)]
        if self.group_leader && !self.leader_reaped {
            if !killed_before_reap {
                child_group::kill_group(pid);
            }
            self.leader_reaped = true;
        }
        #[cfg(not(unix))]
        {
            self.leader_reaped = true;
        }
        Ok(status)
    }

    pub fn wait_with_timeout(&mut self, timeout: std::time::Duration) -> Result<WaitOutcome> {
        if self.child.is_none() {
            anyhow::bail!("child process handle is absent");
        }
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            self.kill_and_reap();
            anyhow::bail!(
                "wall-clock timeout {:?} exceeds representable Instant deadline",
                timeout
            );
        };
        if let Some(status) = self.try_wait()? {
            return Ok(WaitOutcome::Exited(status));
        }
        if let Some(notify) = self.exit_notify.clone() {
            let (lock, cvar) = &*notify;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(status) = self.try_wait()? {
                    return Ok(WaitOutcome::Exited(status));
                }
                let now = Instant::now();
                if now >= deadline {
                    drop(guard);
                    self.kill_and_reap();
                    return Ok(WaitOutcome::TimedOut);
                }
                let remaining = deadline.saturating_duration_since(now);
                if *guard {
                    drop(guard);
                    std::thread::sleep(remaining.min(std::time::Duration::from_micros(100)));
                    guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                } else {
                    let wait_slice = remaining.min(std::time::Duration::from_millis(10));
                    let (next_guard, _) = cvar
                        .wait_timeout(guard, wait_slice)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                }
            }
        } else {
            const BACKOFF_US: [u64; 4] = [100, 500, 2_000, 10_000];
            let mut step = 0usize;
            loop {
                if let Some(status) = self.try_wait()? {
                    return Ok(WaitOutcome::Exited(status));
                }
                let now = Instant::now();
                if now >= deadline {
                    self.kill_and_reap();
                    return Ok(WaitOutcome::TimedOut);
                }
                let remaining = deadline.saturating_duration_since(now);
                let sleep_dur = std::time::Duration::from_micros(BACKOFF_US[step]);
                std::thread::sleep(sleep_dur.min(remaining));
                if step + 1 < BACKOFF_US.len() {
                    step += 1;
                }
            }
        }
    }
}

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// Detailed result of executing or cache-hitting a single run.
#[derive(Clone, Debug)]
pub struct SingleRunOutcome {
    pub record: RunRecord,
    pub first_concurrent_step: Option<u64>,
    pub last_concurrent_step: Option<u64>,
    pub conflict_sites: Vec<String>,
    pub cache_hit: bool,
}

/// Deterministic `(USER, TZ, LANG)` tuple derived from `seed` for `--scrub-env`.
pub fn scrubbed_env_for_seed(seed: u64) -> (&'static str, &'static str, &'static str) {
    const USERS: &[&str] = &[
        "rewind_user",
        "alice",
        "bob",
        "ci_runner",
        "svc_test",
        "nobody",
    ];
    const TZS: &[&str] = &[
        "UTC",
        "America/New_York",
        "America/Los_Angeles",
        "Europe/London",
        "Europe/Berlin",
        "Asia/Tokyo",
        "Australia/Sydney",
        "Pacific/Auckland",
    ];
    const LANGS: &[&str] = &[
        "C",
        "C.UTF-8",
        "en_US.UTF-8",
        "fr_FR.UTF-8",
        "de_DE.UTF-8",
        "ja_JP.UTF-8",
    ];

    let mut rng = SplitMix64::new(seed ^ SCRUB_ENV_SALT);
    let user = USERS[rng.next_bound(USERS.len() as u64) as usize];
    let tz = TZS[rng.next_bound(TZS.len() as u64) as usize];
    let lang = LANGS[rng.next_bound(LANGS.len() as u64) as usize];
    (user, tz, lang)
}

pub(crate) fn build_worker_env_map(
    req: &RunRequest,
    extra_env: &[(String, String)],
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let default_tz = req.timezone.is_empty() || req.timezone == DEFAULT_TIMEZONE;
    let default_locale = req.locale.is_empty() || req.locale == DEFAULT_LOCALE;

    if req.perturbations.scrub_env {
        let (user, tz, lang) = scrubbed_env_for_seed(req.seed);
        env.insert("USER".to_string(), user.to_string());
        env.insert("TZ".to_string(), tz.to_string());
        env.insert("LANG".to_string(), lang.to_string());
        if !default_tz {
            env.insert("TZ".to_string(), req.timezone.clone());
        }
        if !default_locale {
            env.insert("LANG".to_string(), req.locale.clone());
        }
    }

    for (k, v) in extra_env {
        if req.perturbations.scrub_env
            && ((k == "LC_ALL" && v == "C" && default_locale)
                || (k == "TZ" && v == DEFAULT_TIMEZONE && default_tz))
        {
            continue;
        }
        env.insert(k.clone(), v.clone());
    }

    env.insert(
        "REWIND_UNMANAGED_BLOCK_MS".to_string(),
        req.unmanaged_block_ms.to_string(),
    );
    env.insert(
        "REWIND_PARENT_PID".to_string(),
        std::process::id().to_string(),
    );
    env.insert(
        "REWIND_WALL_TIMEOUT_MS".to_string(),
        effective_wall_timeout_ms(req.wall_timeout_ms).to_string(),
    );
    env.insert(
        "REWIND_CLI_PROTOCOL_VERSION".to_string(),
        CLI_PROTOCOL_VERSION.to_string(),
    );

    if let Some(policy) = req.perturbations.unmanaged_policy {
        env.insert(
            "REWIND_UNMANAGED_POLICY".to_string(),
            policy.as_str().to_string(),
        );
    }
    if let Some(ref path) = req.perturbations.executor_descriptors {
        env.insert("REWIND_EXECUTOR_DESCRIPTORS".to_string(), path.clone());
    }
    if let Some(ms) = req.perturbations.queue_delay_max_ms {
        env.insert("REWIND_QUEUE_DELAY_MAX_MS".to_string(), ms.to_string());
    }
    // Recorded sleep scaling (F-PREEMPT-80): both runtimes read these variables, and taking them from the
    // request (not an ad-hoc overlay) is what lets `replay`/`fork` of a sleep-sweep probe re-apply them.
    if let Some(ref factor) = req.perturbations.sleep_scale_factor {
        env.insert("REWIND_SLEEP_SCALE".to_string(), factor.clone());
    }
    if let Some(ref site) = req.perturbations.sleep_scale_site {
        env.insert("REWIND_SLEEP_SITE".to_string(), site.clone());
    }
    if let Some(epoch_ms) = req.perturbations.clock_epoch_ms {
        let preserve_subms_ambient_ns = !req.perturbations.scrub_env
            && non_empty_env_var("REWIND_CLOCK_EPOCH_MS").is_none()
            && non_empty_env_var("REWIND_VIRTUAL_EPOCH_MS").is_none()
            && non_empty_env_var("REWIND_CLOCK_EPOCH_NS")
                .and_then(|raw| raw.parse::<i128>().ok().map(|ns| (raw, ns)))
                .is_some_and(|(_, ns)| {
                    (ns.div_euclid(1_000_000) as i64) == epoch_ms
                        && ns.rem_euclid(1_000_000) != 0
                });
        if preserve_subms_ambient_ns {
            if let Some(raw_ns) = non_empty_env_var("REWIND_CLOCK_EPOCH_NS") {
                env.insert("REWIND_CLOCK_EPOCH_NS".to_string(), raw_ns);
            }
        } else {
            let epoch_ns = i128::from(epoch_ms) * 1_000_000;
            env.insert("REWIND_CLOCK_EPOCH_MS".to_string(), epoch_ms.to_string());
            env.insert("REWIND_CLOCK_EPOCH_NS".to_string(), epoch_ns.to_string());
            env.insert("REWIND_VIRTUAL_EPOCH_MS".to_string(), epoch_ms.to_string());
        }
    }

    env
}

pub(crate) fn build_worker_env_map_for_config(
    req: &RunRequest,
    config: &WorkerConfig,
    extra_env: &[(String, String)],
) -> BTreeMap<String, String> {
    let mut env = build_worker_env_map(req, extra_env);
    if config.port_isolation {
        env.insert("REWIND_PORT_ISOLATION".to_string(), "1".to_string());
        if let Some(start) = config.port_range_start {
            env.insert("REWIND_PORT_RANGE_START".to_string(), start.to_string());
        }
        if let Some(end) = config.port_range_end {
            env.insert("REWIND_PORT_RANGE_END".to_string(), end.to_string());
        }
    }
    env
}

fn apply_worker_env(
    cmd: &mut Command,
    req: &RunRequest,
    config: &WorkerConfig,
    worker_cmd: &WorkerCommand,
    config_path: &Path,
) {
    if req.perturbations.scrub_env {
        cmd.env_clear();
        for key in ["PATH", "JAVA_HOME", "VIRTUAL_ENV", "TMPDIR", "LD_LIBRARY_PATH"] {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        #[cfg(windows)]
        for key in ["SystemRoot", "COMSPEC", "PATHEXT"] {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
    }
    cmd.env("REWIND_CONFIG", config_path);
    for (k, v) in build_worker_env_map_for_config(req, config, &worker_cmd.env) {
        cmd.env(k, v);
    }
}

#[derive(Clone, Debug)]
pub struct WorkerCommand {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
}

pub trait WorkerAdapter: Send + Sync {
    fn build_command(
        &self,
        req: &RunRequest,
        run_dir: &Path,
        config_path: &Path,
    ) -> Result<WorkerCommand>;

    /// Optional persistent JSON-RPC warm-worker command for amortizing runtime startup across seeds.
    fn build_server_command(&self, _req: &RunRequest) -> Result<Option<WorkerCommand>> {
        Ok(None)
    }

    /// Return `true` when this adapter can execute `req` via a persistent warm-worker pool.
    fn supports_warm_pool(&self, req: &RunRequest) -> bool {
        self.build_server_command(req).ok().flatten().is_some()
    }

    /// Stable digest of everything this adapter adds to the launch that `inputs_hash` does not
    /// cover (program, args, env overrides, working directory, worker build). It is part of the
    /// pass-result cache key, so a cached pass never satisfies a request launched differently.
    /// Must not depend on the run directory, process id, or other per-run values.
    fn launch_fingerprint(&self, _req: &RunRequest) -> String {
        String::new()
    }

    /// Optional persisted launch-policy overrides (for example `empty_home` / `empty_path`
    /// interventions from `--sweep-env`) enforced regardless of the inner adapter's defaults.
    fn launch_policy_override(&self) -> RecordedLaunchPolicy {
        RecordedLaunchPolicy::default()
    }
}

/// [`WorkerAdapter`] wrapper enforcing persisted launch-policy interventions (`empty_home`,
/// `empty_path`, `no_warm_pool`) on top of an inner adapter across prove, replay, fork, confirm,
/// and env-sweep probes.
pub struct LaunchPolicyAdapter {
    inner: Box<dyn WorkerAdapter>,
    policy: RecordedLaunchPolicy,
}

impl LaunchPolicyAdapter {
    pub fn new(inner: Box<dyn WorkerAdapter>, mut policy: RecordedLaunchPolicy) -> Self {
        if policy.empty_home || policy.empty_path {
            policy.no_warm_pool = true;
        }
        Self { inner, policy }
    }

    pub fn empty_home_path(
        inner: Box<dyn WorkerAdapter>,
        empty_home: bool,
        empty_path: bool,
    ) -> Self {
        Self::new(
            inner,
            RecordedLaunchPolicy {
                empty_home,
                empty_path,
                no_warm_pool: empty_home || empty_path,
                ..RecordedLaunchPolicy::default()
            },
        )
    }
}

fn apply_launch_policy_to_command(cmd: &mut WorkerCommand, policy: &RecordedLaunchPolicy) {
    if policy.empty_home {
        cmd.env.retain(|(k, _)| k != "HOME");
        cmd.env.push(("HOME".to_string(), String::new()));
    }
    if policy.empty_path {
        cmd.env.retain(|(k, _)| k != "PATH");
        cmd.env.push(("PATH".to_string(), String::new()));
    }
}

fn mix_launch_policy_fingerprint(inner_fp: String, policy: &RecordedLaunchPolicy) -> String {
    if !policy.empty_home && !policy.empty_path {
        return inner_fp;
    }
    use sha2::{Digest, Sha256};
    let uncacheable = crate::hash::is_uncacheable_inputs_hash(&inner_fp);
    let mut h = Sha256::new();
    h.update(b"rewind-launch-policy-v1\0");
    h.update((inner_fp.len() as u64).to_le_bytes());
    h.update(inner_fp.as_bytes());
    h.update([u8::from(policy.empty_home), u8::from(policy.empty_path)]);
    let digest = format!("sha256:{}", hex::encode(h.finalize()));
    if uncacheable {
        format!("{}{digest}", crate::hash::UNCACHEABLE_INPUTS_HASH_PREFIX)
    } else {
        digest
    }
}

impl WorkerAdapter for LaunchPolicyAdapter {
    fn build_command(
        &self,
        req: &RunRequest,
        run_dir: &Path,
        config_path: &Path,
    ) -> Result<WorkerCommand> {
        let mut cmd = self.inner.build_command(req, run_dir, config_path)?;
        apply_launch_policy_to_command(&mut cmd, &self.policy);
        Ok(cmd)
    }

    fn build_server_command(&self, req: &RunRequest) -> Result<Option<WorkerCommand>> {
        if self.policy.empty_home
            || self.policy.empty_path
            || self.policy.no_warm_pool
            || self.policy.port_isolation
            || self.policy.netns
        {
            return Ok(None);
        }
        self.inner.build_server_command(req)
    }

    fn supports_warm_pool(&self, req: &RunRequest) -> bool {
        if self.policy.empty_home
            || self.policy.empty_path
            || self.policy.no_warm_pool
            || self.policy.port_isolation
            || self.policy.netns
        {
            return false;
        }
        self.inner.supports_warm_pool(req)
    }

    fn launch_fingerprint(&self, req: &RunRequest) -> String {
        mix_launch_policy_fingerprint(self.inner.launch_fingerprint(req), &self.policy)
    }

    fn launch_policy_override(&self) -> RecordedLaunchPolicy {
        self.policy.clone()
    }
}

/// Borrowed-inner [`WorkerAdapter`] wrapper enforcing persisted launch-policy interventions.
pub struct LaunchPolicyRefAdapter<'a> {
    inner: &'a dyn WorkerAdapter,
    policy: RecordedLaunchPolicy,
}

impl<'a> LaunchPolicyRefAdapter<'a> {
    pub fn new(inner: &'a dyn WorkerAdapter, mut policy: RecordedLaunchPolicy) -> Self {
        if policy.empty_home || policy.empty_path {
            policy.no_warm_pool = true;
        }
        Self { inner, policy }
    }
}

impl WorkerAdapter for LaunchPolicyRefAdapter<'_> {
    fn build_command(
        &self,
        req: &RunRequest,
        run_dir: &Path,
        config_path: &Path,
    ) -> Result<WorkerCommand> {
        let mut cmd = self.inner.build_command(req, run_dir, config_path)?;
        apply_launch_policy_to_command(&mut cmd, &self.policy);
        Ok(cmd)
    }

    fn build_server_command(&self, req: &RunRequest) -> Result<Option<WorkerCommand>> {
        if self.policy.empty_home
            || self.policy.empty_path
            || self.policy.no_warm_pool
            || self.policy.port_isolation
            || self.policy.netns
        {
            return Ok(None);
        }
        self.inner.build_server_command(req)
    }

    fn supports_warm_pool(&self, req: &RunRequest) -> bool {
        if self.policy.empty_home
            || self.policy.empty_path
            || self.policy.no_warm_pool
            || self.policy.port_isolation
            || self.policy.netns
        {
            return false;
        }
        self.inner.supports_warm_pool(req)
    }

    fn launch_fingerprint(&self, req: &RunRequest) -> String {
        mix_launch_policy_fingerprint(self.inner.launch_fingerprint(req), &self.policy)
    }

    fn launch_policy_override(&self) -> RecordedLaunchPolicy {
        self.policy.clone()
    }
}

/// Wrap `inner` in [`LaunchPolicyAdapter`] when `policy` carries any persisted execution or
/// environment overrides that downstream runners must inherit.
pub fn maybe_wrap_launch_policy_adapter(
    inner: Box<dyn WorkerAdapter>,
    policy: &RecordedLaunchPolicy,
) -> Box<dyn WorkerAdapter> {
    if policy.empty_home
        || policy.empty_path
        || policy.port_isolation
        || policy.port_range_base.is_some()
        || policy.port_range_size.is_some()
        || policy.unmanaged_block_ms.is_some()
        || !policy.conflict_sites.is_empty()
        || policy.pct_horizon.is_some()
        || policy.first_concurrent_step.is_some()
        || policy.last_concurrent_step.is_some()
        || policy.clock_epoch_ms.is_some()
        || policy.netns
        || policy.no_warm_pool
    {
        Box::new(LaunchPolicyAdapter::new(inner, policy.clone()))
    } else {
        inner
    }
}

fn is_rewind_argfile_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with("rewind-") && name.ends_with(".args"))
}

/// Returns `true` when `arg` is syntactically an `@...rewind-*.args` JVM argfile token.
pub fn is_rewind_argfile_token(arg: &str) -> bool {
    let Some(raw_path) = arg.strip_prefix('@') else {
        return false;
    };
    is_rewind_argfile_path(Path::new(raw_path))
}

fn parse_rewind_cp_argfile_path(path: &Path) -> Option<String> {
    if !is_rewind_argfile_path(path) {
        return None;
    }
    let content = fs::read_to_string(path).ok()?;
    let inner = content.strip_prefix("-cp \"")?.strip_suffix("\"\n")?;
    let mut chars = inner.chars();
    let mut cp = String::new();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\n' || c == '\r' {
            return None;
        }
        cp.push(if c == '\\' {
            match chars.next()? {
                'n' => '\n',
                'r' => '\r',
                other => other,
            }
        } else {
            c
        });
    }
    Some(cp)
}

/// Returns `Some(jar_path)` when `arg` is a `-javaagent:<jar>[=opts]` option with a
/// non-empty JAR path.
pub fn javaagent_jar_path(arg: &str) -> Option<&Path> {
    let rest = arg.strip_prefix("-javaagent:")?;
    let jar_str = rest.split_once('=').map_or(rest, |(jar, _)| jar);
    if jar_str.is_empty() {
        return None;
    }
    Some(Path::new(jar_str))
}

/// Returns `Some(path)` when `arg` is a `-Drewind.classSummaryFile=<path>` option with a
/// non-empty path.
pub fn class_summary_file_path(arg: &str) -> Option<&Path> {
    let raw = arg.strip_prefix("-Drewind.classSummaryFile=")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(Path::new(trimmed))
    }
}

fn feed_external_file_fingerprint(
    feed: &mut impl FnMut(&str),
    tag: &str,
    raw_path: Option<&Path>,
    resolve_against_cwd: &impl Fn(&Path) -> PathBuf,
    uncacheable: &mut bool,
) {
    let Some(raw) = raw_path else {
        *uncacheable = true;
        feed(&format!("{tag}-missing"));
        return;
    };
    let resolved = resolve_against_cwd(raw);
    match fs::symlink_metadata(&resolved) {
        Ok(lmeta) => {
            if lmeta.file_type().is_symlink() {
                let target_str = fs::read_link(&resolved)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|e| format!("<unreadable:{e}>"));
                feed(&format!("{tag}-symlink"));
                feed(&target_str);
            }
            match fs::metadata(&resolved) {
                Ok(m) if m.is_file() => match crate::hash::hash_file_sha256(&resolved) {
                    Ok(digest) => {
                        feed(&format!("{tag}-sha256"));
                        feed(&hex::encode(digest));
                    }
                    Err(_) => {
                        *uncacheable = true;
                        feed(&format!("{tag}-unreadable"));
                    }
                },
                Ok(_) => {
                    *uncacheable = true;
                    feed(&format!("{tag}-nonfile"));
                }
                Err(_) => {
                    *uncacheable = true;
                    feed(&format!("{tag}-missing"));
                }
            }
        }
        Err(_) => {
            *uncacheable = true;
            feed(&format!("{tag}-missing"));
        }
    }
}

/// Returns `Some(path)` when `arg` is a user `@argfile` token (starts with `@`, has a
/// non-empty path, and does not parse as an internally generated Rewind classpath
/// `@...rewind-*.args` file).
pub fn non_rewind_argfile_path(arg: &str) -> Option<&Path> {
    let raw_path = arg.strip_prefix('@')?;
    if raw_path.is_empty() || parse_rewind_cp_argfile_token(arg).is_some() {
        return None;
    }
    Some(Path::new(raw_path))
}

/// Read an ephemeral `@...rewind-*.args` classpath file and recover its unescaped classpath.
pub fn parse_rewind_cp_argfile_token(arg: &str) -> Option<String> {
    let raw_path = arg.strip_prefix('@')?;
    parse_rewind_cp_argfile_path(Path::new(raw_path))
}

/// Expand any readable `@...rewind-*.args` classpath tokens in `command` into durable `["-cp", cp]` pairs.
pub fn expand_rewind_argfiles_in_command(command: &[String]) -> Vec<String> {
    let mut expanded = Vec::with_capacity(command.len());
    for arg in command {
        if let Some(cp) = parse_rewind_cp_argfile_token(arg) {
            expanded.push("-cp".to_string());
            expanded.push(cp);
        } else {
            expanded.push(arg.clone());
        }
    }
    expanded
}

/// Canonical digest of referenced `-javaagent:` / `-agentpath:` / `-Xbootclasspath*` /
/// `@argfile` / `-XX:VMOptionsFile=` / `-XX:Flags=` / `-Drewind.classSummaryFile=` files inside
/// `JAVA_TOOL_OPTIONS`, `_JAVA_OPTIONS`, and `JDK_JAVA_OPTIONS`.
///
/// Explicit values in `explicit_env` override inherited environment variables; inherited values are
/// consulted only when `include_inherited` is `true` (i.e. `--scrub-env` is disabled).
pub fn jvm_env_options_fingerprint(
    explicit_env: &[(String, String)],
    cwd: Option<&Path>,
    include_inherited: bool,
) -> (String, bool) {
    use sha2::{Digest, Sha256};

    let mut active_vars: Vec<(&str, String)> = Vec::new();
    for &key in JVM_TOOL_OPTIONS_ENV_KEYS {
        let explicit_val = explicit_env
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone());
        let val = explicit_val.or_else(|| include_inherited.then(|| std::env::var(key).ok()).flatten());
        if let Some(raw) = val {
            if !raw.trim().is_empty() {
                active_vars.push((key, raw));
            }
        }
    }
    if active_vars.is_empty() {
        return (String::new(), false);
    }

    let mut h = Sha256::new();
    h.update(b"rewind-jvm-env-opts-v1\0");
    let mut uncacheable = false;
    for (key, raw) in active_vars {
        h.update(key.as_bytes());
        h.update(b"\0");
        h.update(raw.as_bytes());
        h.update(b"\0");
        let tokens = crate::hash::parse_java_env_options_tokens(&raw);
        let mut audit =
            crate::hash::inspect_jvm_tokens_external_inputs(&tokens, cwd, false, false);
        uncacheable |= audit.uncacheable;
        crate::hash::feed_jvm_audit_into_hasher(&mut h, &audit);
        audit.symlink_entries.sort();
        audit.symlink_entries.dedup();
        for (label, target_info) in &audit.symlink_entries {
            h.update(b"symlink\0");
            h.update(label.as_bytes());
            h.update(b"\0");
            h.update(target_info.as_bytes());
            h.update(b"\0");
        }
    }
    if uncacheable {
        h.update(b"uncacheable\0");
    }
    (format!("sha256:{}", hex::encode(h.finalize())), uncacheable)
}

/// Canonical digest of a [`WorkerCommand`] (program, args, env sorted by key, cwd) for
/// [`WorkerAdapter::launch_fingerprint`] implementations.
pub fn worker_command_fingerprint(cmd: &WorkerCommand, extra: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut feed = |s: &str| {
        h.update((s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };
    feed("rewind-launch-v1");
    feed(&cmd.program);
    let resolve_against_cwd = |raw_path: &Path| -> PathBuf {
        if raw_path.is_relative() {
            match cmd.cwd.as_deref().filter(|c| !c.as_os_str().is_empty()) {
                Some(cwd) => cwd.join(raw_path),
                None => raw_path.to_path_buf(),
            }
        } else {
            raw_path.to_path_buf()
        }
    };
    let mut expanded_args: Vec<String> = Vec::with_capacity(cmd.args.len());
    for arg in &cmd.args {
        if let Some(raw_path) = arg.strip_prefix('@').filter(|s| !s.is_empty()) {
            let resolved = resolve_against_cwd(Path::new(raw_path));
            if let Some(cp) = parse_rewind_cp_argfile_path(&resolved) {
                expanded_args.push("-cp".to_string());
                expanded_args.push(cp);
            } else {
                expanded_args.push(arg.clone());
            }
        } else {
            expanded_args.push(arg.clone());
        }
    }
    feed(&expanded_args.len().to_string());
    for a in &expanded_args {
        feed(a);
    }

    let mut args_audit = crate::hash::inspect_jvm_tokens_external_inputs(
        &expanded_args,
        cmd.cwd.as_deref(),
        true,
        false,
    );
    let mut uncacheable = args_audit.uncacheable;
    let has_class_summary_arg = args_audit.saw_class_summary_arg;
    let mut audit_h = Sha256::new();
    crate::hash::feed_jvm_audit_into_hasher(&mut audit_h, &args_audit);
    feed("jvm-args-audit");
    feed(&hex::encode(audit_h.finalize()));
    args_audit.symlink_entries.sort();
    args_audit.symlink_entries.dedup();
    for (label, target_info) in &args_audit.symlink_entries {
        feed("symlink");
        feed(label);
        feed(target_info);
    }

    // Later duplicates win, as with `Command::env`.
    let env: BTreeMap<&str, &str> = cmd
        .env
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    feed(&env.len().to_string());
    for (k, v) in &env {
        feed(k);
        feed(v);
    }
    let (cmd_env_opts_fp, cmd_env_opts_uncacheable) =
        jvm_env_options_fingerprint(&cmd.env, cmd.cwd.as_deref(), false);
    if !cmd_env_opts_fp.is_empty() {
        feed("jvm-env-opts");
        feed(&cmd_env_opts_fp);
    }
    uncacheable |= cmd_env_opts_uncacheable;
    if !has_class_summary_arg {
        if let Some(&val) = env.get("REWIND_CLASS_SUMMARY_FILE") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                feed_external_file_fingerprint(
                    &mut feed,
                    "class-summary",
                    Some(Path::new(trimmed)),
                    &resolve_against_cwd,
                    &mut uncacheable,
                );
            }
        }
    }
    feed(&cmd.cwd.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
    feed(&extra.len().to_string());
    for e in extra {
        feed(e);
    }
    if uncacheable {
        feed("uncacheable");
    }
    let digest = format!("sha256:{}", hex::encode(h.finalize()));
    if uncacheable {
        format!("{}{digest}", crate::hash::UNCACHEABLE_INPUTS_HASH_PREFIX)
    } else {
        digest
    }
}

const DEFAULT_PARENT_EVENTS_CACHE_CAPACITY: usize = 32;

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct ParentEventsCacheKey {
    path: PathBuf,
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    content_sample_hash: [u8; 32],
}

fn parent_events_cache_key(path: &Path) -> Result<ParentEventsCacheKey> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};

    let canonical = path.canonicalize()?;
    let mut file = File::open(&canonical)?;
    let meta = file.metadata()?;
    let len = meta.len();
    let modified = meta.modified()?;

    const SAMPLE_LEN: u64 = 4096;
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    if len <= SAMPLE_LEN * 3 {
        let mut buf = [0u8; (SAMPLE_LEN * 3) as usize];
        let slice = &mut buf[..len as usize];
        file.read_exact(slice)?;
        hasher.update(slice);
    } else {
        let mut buf = [0u8; SAMPLE_LEN as usize];
        let offsets = [0u64, (len - SAMPLE_LEN) / 2, len - SAMPLE_LEN];
        for offset in offsets {
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut buf)?;
            hasher.update(buf);
        }
    }
    let content_sample_hash: [u8; 32] = hasher.finalize().into();

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(ParentEventsCacheKey {
            path: canonical,
            len,
            modified,
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            content_sample_hash,
        })
    }
    #[cfg(not(unix))]
    {
        Ok(ParentEventsCacheKey {
            path: canonical,
            len,
            modified,
            content_sample_hash,
        })
    }
}

#[derive(Debug)]
struct InFlightSlot {
    state: Mutex<Option<std::result::Result<std::sync::Arc<Vec<CanonicalEvent>>, String>>>,
    cvar: std::sync::Condvar,
}

#[derive(Debug, Default)]
struct ParentEventsCacheState {
    entries: std::collections::VecDeque<(
        ParentEventsCacheKey,
        std::sync::Arc<Vec<CanonicalEvent>>,
    )>,
    in_flight: std::collections::HashMap<ParentEventsCacheKey, std::sync::Arc<InFlightSlot>>,
    hits: usize,
    misses: usize,
}

struct InFlightCleanupGuard<'a> {
    cache: &'a ParentEventsCache,
    key: Option<ParentEventsCacheKey>,
    slot: std::sync::Arc<InFlightSlot>,
    completed: bool,
}

impl Drop for InFlightCleanupGuard<'_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if let Some(key) = self.key.take() {
            let mut state = self.cache.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight.remove(&key);
        }
        let mut slot_guard = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
        if slot_guard.is_none() {
            *slot_guard = Some(Err("parent events loader panicked".to_string()));
        }
        self.slot.cvar.notify_all();
    }
}

/// Thread-safe bounded LRU cache of validated parent event traces keyed by
/// `(canonical_path, len, modified, unix metadata, content_sample_hash)` with
/// single-flight coalescing of concurrent loads.
#[derive(Debug)]
pub struct ParentEventsCache {
    max_entries: usize,
    inner: Mutex<ParentEventsCacheState>,
}

impl ParentEventsCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            inner: Mutex::new(ParentEventsCacheState::default()),
        }
    }

    pub(crate) fn get_or_load_with<F>(
        &self,
        path: &Path,
        loader: F,
    ) -> Result<std::sync::Arc<Vec<CanonicalEvent>>>
    where
        F: FnOnce(&Path) -> Result<Vec<CanonicalEvent>>,
    {
        let key = parent_events_cache_key(path)?;
        let slot = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = state.entries.iter().position(|(k, _)| k == &key) {
                let (k, events) = state.entries.remove(pos).expect("valid cache index");
                let out = events.clone();
                state.entries.push_back((k, events));
                state.hits += 1;
                return Ok(out);
            }
            if let Some(existing_slot) = state.in_flight.get(&key).cloned() {
                drop(state);
                let mut slot_guard = existing_slot
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                while slot_guard.is_none() {
                    slot_guard = existing_slot
                        .cvar
                        .wait(slot_guard)
                        .unwrap_or_else(|e| e.into_inner());
                }
                match slot_guard.as_ref().expect("in-flight slot populated") {
                    Ok(events) => {
                        let out = events.clone();
                        drop(slot_guard);
                        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        state.hits += 1;
                        return Ok(out);
                    }
                    Err(msg) => return Err(anyhow::anyhow!("{msg}")),
                }
            }
            let slot = std::sync::Arc::new(InFlightSlot {
                state: Mutex::new(None),
                cvar: std::sync::Condvar::new(),
            });
            state.in_flight.insert(key.clone(), slot.clone());
            state.misses += 1;
            slot
        };

        let mut guard = InFlightCleanupGuard {
            cache: self,
            key: Some(key.clone()),
            slot: slot.clone(),
            completed: false,
        };

        let loaded = loader(path).map(std::sync::Arc::new);

        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight.remove(&key);
            if let Ok(ref events) = loaded {
                if let Some(pos) = state.entries.iter().position(|(k, _)| k == &key) {
                    state.entries.remove(pos);
                } else {
                    while state.entries.len() >= self.max_entries {
                        state.entries.pop_front();
                    }
                }
                state.entries.push_back((key.clone(), events.clone()));
            }
        }
        {
            let mut slot_guard = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            *slot_guard = Some(match &loaded {
                Ok(ev) => Ok(ev.clone()),
                Err(e) => Err(format!("{e:#}")),
            });
            slot.cvar.notify_all();
        }
        guard.completed = true;
        drop(guard);
        loaded
    }

    pub fn get_or_load(&self, path: &Path) -> Result<std::sync::Arc<Vec<CanonicalEvent>>> {
        self.get_or_load_with(path, |p| read_and_validate_events(p).map(|(evs, _)| evs))
    }

    pub fn hits(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).hits
    }

    pub fn misses(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).misses
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .clear();
    }
}

pub fn global_parent_events_cache() -> &'static ParentEventsCache {
    static CACHE: std::sync::OnceLock<ParentEventsCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| ParentEventsCache::new(DEFAULT_PARENT_EVENTS_CACHE_CAPACITY))
}

fn cached_parent_events(path: &Path) -> Result<std::sync::Arc<Vec<CanonicalEvent>>> {
    global_parent_events_cache().get_or_load(path)
}

pub const PROBE_OUTCOME_SLOT_MAGIC: &[u8; 8] = b"RWPO0001";
pub const PROBE_OUTCOME_SLOT_SIZE: usize = 96;

pub const PROBE_FLAG_TARGET_REACHED: u64 = 1 << 0;
pub const PROBE_FLAG_REPLAYABLE: u64 = 1 << 1;
pub const PROBE_FLAG_VALID_COMPLETION: u64 = 1 << 2;
pub const PROBE_FLAG_HAS_DECIDING_STEP: u64 = 1 << 3;
pub const PROBE_FLAG_PASS_FAST: u64 = 1 << 4;

fn run_status_to_u32(status: RunStatus) -> u32 {
    match status {
        RunStatus::Pass => 0,
        RunStatus::Fail => 1,
        RunStatus::Timeout => 2,
        RunStatus::Deadlock => 3,
        RunStatus::Divergence => 4,
        RunStatus::UnmanagedError => 5,
        RunStatus::HarnessError => 6,
        RunStatus::Error => 7,
    }
}

fn run_status_from_u32(raw: u32) -> Result<RunStatus> {
    match raw {
        0 => Ok(RunStatus::Pass),
        1 => Ok(RunStatus::Fail),
        2 => Ok(RunStatus::Timeout),
        3 => Ok(RunStatus::Deadlock),
        4 => Ok(RunStatus::Divergence),
        5 => Ok(RunStatus::UnmanagedError),
        6 => Ok(RunStatus::HarnessError),
        7 => Ok(RunStatus::Error),
        _ => anyhow::bail!("invalid RunStatus discriminant {raw} in ProbeOutcomeSlot"),
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Compact 96-byte fixed-layout binary probe outcome slot (`RWPO0001`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProbeOutcomeSlot {
    pub status: RunStatus,
    pub exit_code: i32,
    pub steps: u64,
    pub virtual_time_ns: u64,
    pub event_count: u64,
    pub flags: u64,
    pub event_hash: [u8; 32],
    pub deciding_step: Option<u64>,
    pub seed: u64,
}

impl ProbeOutcomeSlot {
    pub fn to_bytes(&self) -> [u8; PROBE_OUTCOME_SLOT_SIZE] {
        let mut buf = [0u8; PROBE_OUTCOME_SLOT_SIZE];
        let mut flags = self.flags;
        if self.deciding_step.is_some() {
            flags |= PROBE_FLAG_HAS_DECIDING_STEP;
        } else {
            flags &= !PROBE_FLAG_HAS_DECIDING_STEP;
        }
        buf[0..8].copy_from_slice(PROBE_OUTCOME_SLOT_MAGIC);
        buf[8..12].copy_from_slice(&run_status_to_u32(self.status).to_le_bytes());
        buf[12..16].copy_from_slice(&self.exit_code.to_le_bytes());
        buf[16..24].copy_from_slice(&self.steps.to_le_bytes());
        buf[24..32].copy_from_slice(&self.virtual_time_ns.to_le_bytes());
        buf[32..40].copy_from_slice(&self.event_count.to_le_bytes());
        buf[40..48].copy_from_slice(&flags.to_le_bytes());
        buf[48..80].copy_from_slice(&self.event_hash);
        buf[80..88].copy_from_slice(&self.deciding_step.unwrap_or(u64::MAX).to_le_bytes());
        buf[88..96].copy_from_slice(&self.seed.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self> {
        if buf.len() != PROBE_OUTCOME_SLOT_SIZE {
            anyhow::bail!(
                "invalid ProbeOutcomeSlot length: expected {PROBE_OUTCOME_SLOT_SIZE}, got {}",
                buf.len()
            );
        }
        if &buf[0..8] != PROBE_OUTCOME_SLOT_MAGIC {
            anyhow::bail!("invalid ProbeOutcomeSlot magic header");
        }
        let status = run_status_from_u32(u32::from_le_bytes(buf[8..12].try_into().unwrap()))?;
        let exit_code = i32::from_le_bytes(buf[12..16].try_into().unwrap());
        let steps = u64::from_le_bytes(buf[16..24].try_into().unwrap());
        let virtual_time_ns = u64::from_le_bytes(buf[24..32].try_into().unwrap());
        let event_count = u64::from_le_bytes(buf[32..40].try_into().unwrap());
        let flags = u64::from_le_bytes(buf[40..48].try_into().unwrap());
        let mut event_hash = [0u8; 32];
        event_hash.copy_from_slice(&buf[48..80]);
        let raw_deciding = u64::from_le_bytes(buf[80..88].try_into().unwrap());
        let deciding_step = if (flags & PROBE_FLAG_HAS_DECIDING_STEP) != 0 && raw_deciding != u64::MAX
        {
            Some(raw_deciding)
        } else {
            None
        };
        let seed = u64::from_le_bytes(buf[88..96].try_into().unwrap());
        Ok(Self {
            status,
            exit_code,
            steps,
            virtual_time_ns,
            event_count,
            flags,
            event_hash,
            deciding_step,
            seed,
        })
    }

    pub fn parse_event_hash_bytes(hex_or_prefixed: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        let trimmed = hex_or_prefixed.trim();
        let hex_str = trimmed
            .strip_prefix("sha256:")
            .or_else(|| trimmed.strip_prefix("SHA256:"))
            .unwrap_or(trimmed);
        let bytes = hex_str.as_bytes();
        if bytes.len() != 64 {
            return out;
        }
        for (i, chunk) in bytes.chunks_exact(2).enumerate() {
            let Some(hi) = hex_nibble(chunk[0]) else {
                return [0u8; 32];
            };
            let Some(lo) = hex_nibble(chunk[1]) else {
                return [0u8; 32];
            };
            out[i] = (hi << 4) | lo;
        }
        out
    }

    pub fn event_hash_hex(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(7 + 64);
        out.push_str("sha256:");
        for b in self.event_hash {
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    pub fn from_run_record(rec: &RunRecord, deciding_step: Option<u64>) -> Self {
        let mut flags = 0u64;
        if rec.target_reached == Some(true) {
            flags |= PROBE_FLAG_TARGET_REACHED;
        }
        if rec.is_replayable() {
            flags |= PROBE_FLAG_REPLAYABLE;
        }
        if rec.valid_completion == Some(true) {
            flags |= PROBE_FLAG_VALID_COMPLETION;
        }
        if deciding_step.is_some() {
            flags |= PROBE_FLAG_HAS_DECIDING_STEP;
        }
        Self {
            status: rec.status,
            exit_code: rec.exit_code,
            steps: rec.steps,
            virtual_time_ns: rec.virtual_time_ns,
            event_count: rec.event_count,
            flags,
            event_hash: Self::parse_event_hash_bytes(&rec.event_hash),
            deciding_step,
            seed: rec.seed,
        }
    }

    pub fn write_slots_to_file(path: &Path, slots: &[Self]) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut buf = Vec::with_capacity(slots.len() * PROBE_OUTCOME_SLOT_SIZE);
        for slot in slots {
            buf.extend_from_slice(&slot.to_bytes());
        }
        fs::write(path, &buf)
            .with_context(|| format!("failed to write ProbeOutcomeSlot file {}", path.display()))
    }

    pub fn read_slots_from_file(path: &Path) -> Result<Vec<Self>> {
        let bytes = fs::read(path)
            .with_context(|| format!("failed to read ProbeOutcomeSlot file {}", path.display()))?;
        if bytes.len() % PROBE_OUTCOME_SLOT_SIZE != 0 {
            anyhow::bail!(
                "corrupt ProbeOutcomeSlot file {}: byte length {} is not a multiple of {PROBE_OUTCOME_SLOT_SIZE}",
                path.display(),
                bytes.len()
            );
        }
        bytes
            .chunks_exact(PROBE_OUTCOME_SLOT_SIZE)
            .map(Self::from_bytes)
            .collect()
    }

    pub fn write_slot_at(file: &mut File, index: usize, slot: &Self) -> Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let offset = (index as u64)
            .checked_mul(PROBE_OUTCOME_SLOT_SIZE as u64)
            .context("ProbeOutcomeSlot index offset overflow")?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&slot.to_bytes())?;
        Ok(())
    }

    pub fn read_slot_at(file: &mut File, index: usize) -> Result<Self> {
        use std::io::{Read, Seek, SeekFrom};
        let offset = (index as u64)
            .checked_mul(PROBE_OUTCOME_SLOT_SIZE as u64)
            .context("ProbeOutcomeSlot index offset overflow")?;
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = [0u8; PROBE_OUTCOME_SLOT_SIZE];
        file.read_exact(&mut buf)?;
        Self::from_bytes(&buf)
    }
}

fn normalize_run_env_defaults(req: &RunRequest) -> (u32, String, String) {
    let virtual_cpus = if req.virtual_cpus == 0 {
        DEFAULT_VIRTUAL_CPUS
    } else {
        req.virtual_cpus
    };
    // Seeded --tz-chaos/--locale-chaos are resolved here so run.json, the cache key and the
    // worker config all carry the zone/locale the worker is actually launched with.
    let timezone = crate::prng::perturbation_caps::effective_timezone(
        req.runtime,
        req.seed,
        &req.timezone,
        &req.perturbations,
    );
    let locale = crate::prng::perturbation_caps::effective_locale(
        req.runtime,
        req.seed,
        &req.locale,
        &req.perturbations,
    );
    (virtual_cpus, timezone, locale)
}

fn base_run_id_for_req_with_policy(req: &RunRequest, policy: &RecordedLaunchPolicy) -> String {
    let mut fork_tag = match &req.mode {
        RunMode::Check => String::new(),
        RunMode::Replay { parent_run_id, .. } => format!("replay:{parent_run_id}"),
        RunMode::Fork {
            parent_run_id,
            from_step,
            ..
        } => format!("fork:{parent_run_id}@{from_step}"),
    };
    if let Some(fs) = req.forced_step {
        fork_tag.push_str(&format!(":force@{fs}"));
    }
    if let Some(ft) = req.forced_tid {
        fork_tag.push_str(&format!(":tid={ft}"));
    }
    if req.record_branch_points {
        fork_tag.push_str(":bp");
    }

    let (virtual_cpus, timezone, locale) = normalize_run_env_defaults(req);
    if virtual_cpus != DEFAULT_VIRTUAL_CPUS {
        fork_tag.push_str(&format!(":vcpus={virtual_cpus}"));
    }
    if timezone != DEFAULT_TIMEZONE {
        fork_tag.push_str(&format!(":tz={timezone}"));
    }
    if locale != DEFAULT_LOCALE {
        fork_tag.push_str(&format!(":loc={locale}"));
    }
    let mut norm_p = req.perturbations.clone();
    norm_p.target_kind = None;
    norm_p.preempt_on = None;
    norm_p.calibration = Default::default();
    if !norm_p.is_default() {
        use sha2::{Digest, Sha256};
        let encoded = serde_json::to_vec(&norm_p).unwrap_or_default();
        let digest = hex::encode(&Sha256::digest(&encoded)[..8]);
        fork_tag.push_str(&format!(":p={digest}"));
    }
    let ambient = ambient_execution_override_entries(req);
    if !ambient.is_empty() {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for (k, v) in ambient {
            h.update((k.len() as u64).to_le_bytes());
            h.update(k.as_bytes());
            h.update((v.len() as u64).to_le_bytes());
            h.update(v.as_bytes());
        }
        let digest = hex::encode(&h.finalize()[..8]);
        fork_tag.push_str(&format!(":amb={digest}"));
    }
    if policy.empty_home {
        fork_tag.push_str(":empty_home");
    }
    if policy.empty_path {
        fork_tag.push_str(":empty_path");
    }

    RunStore::compute_base_run_id(
        req.runtime,
        &req.target,
        &req.inputs_hash,
        req.strategy,
        req.seed,
        req.depth,
        &fork_tag,
    )
}

#[cfg_attr(not(test), allow(dead_code))]
fn base_run_id_for_req(req: &RunRequest) -> String {
    base_run_id_for_req_with_policy(req, &RecordedLaunchPolicy::default())
}

/// F-RTSOUND-02: a non-pass verdict the worker wrote before the wall clock ran out (the agent's abort
/// supervisor finalizes an abort whose threads could not unwind). It keeps the original failure instead of
/// the synthetic `wall_timeout`. A pass followed by a hang stays a wall timeout.
fn read_failed_worker_result(path: &Path) -> Option<WorkerResult> {
    let text = fs::read_to_string(path).ok()?;
    let parsed: WorkerResult = serde_json::from_str(&text).ok()?;
    (parsed.status != RunStatus::Pass).then_some(parsed)
}

/// F-FRAME-01: time the CLI allows past `--wall-timeout` before it kills a worker. The worker's own watchdog
/// fires at the limit and records where it was stuck within `limit/25` (200 ms..2 s), always inside this grace,
/// so its diagnostic wins over the CLI's bare kill.
pub fn watchdog_kill_grace_ms(wall_timeout_ms: u64) -> u64 {
    (wall_timeout_ms / 20).clamp(250, 5_000)
}

/// F-FRAME-01: a worker that died by a signal or by the in-JVM watchdog's exit 137 without writing a result,
/// at or after 95% of the wall-clock limit, ran out of wall-clock time; it is not an ordinary non-zero exit.
pub fn is_watchdog_wall_timeout_exit(
    exit_code: Option<i32>,
    elapsed_ms: u64,
    wall_timeout_ms: u64,
) -> bool {
    matches!(exit_code, None | Some(137))
        && wall_timeout_ms > 0
        && elapsed_ms.saturating_mul(100) >= wall_timeout_ms.saturating_mul(95)
}

fn watchdog_wall_timeout_worker_result(wall_timeout_ms: u64) -> WorkerResult {
    let mut r = harness_error_worker_result(
        137,
        "wall_timeout",
        format!(
            "worker exceeded wall-clock timeout of {wall_timeout_ms}ms (killed by the in-process watchdog); \
             raise --wall-timeout or see stderr.log"
        ),
    );
    r.status = RunStatus::Timeout;
    r
}

fn harness_error_worker_result(exit_code: i32, kind: &str, message: String) -> WorkerResult {
    WorkerResult {
        status: RunStatus::HarnessError,
        exit_code,
        steps: 0,
        virtual_time_ns: 0,
        event_count: None,
        event_hash: None,
        failure: Some(FailureInfo {
            kind: kind.to_string(),
            message,
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        }),
        first_concurrent_step: None,
        last_concurrent_step: None,
        had_unmanaged: false,
        had_external_io: false,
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
        instrumentation_gaps: None,
    }
}

pub(crate) struct PreparedRun {
    pub(crate) run_id: String,
    pub(crate) abs_run_dir: PathBuf,
    pub(crate) worker_config: WorkerConfig,
    pub(crate) parent_run_id: Option<String>,
    pub(crate) fork_from_step: Option<u64>,
    pub(crate) replay_reseed_after_step: Option<u64>,
    pub(crate) effective_pass_fast: bool,
    pub(crate) virtual_cpus: u32,
    pub(crate) timezone: String,
    pub(crate) locale: String,
}

/// Check `ResultCache` for a matching deterministic pass before launching a worker.
///
/// `launch_fingerprint` is `WorkerAdapter::launch_fingerprint(req)` of the adapter that would run it.
#[cfg(test)]
pub(crate) fn check_result_cache(
    store: &RunStore,
    req: &RunRequest,
    launch_fingerprint: &str,
) -> Result<(Option<(ResultCache, String)>, Option<SingleRunOutcome>)> {
    check_result_cache_with_policy(
        store,
        req,
        launch_fingerprint,
        &RecordedLaunchPolicy::default(),
    )
}

pub(crate) fn check_warm_result_cache_with_policy(
    store: &RunStore,
    req: &RunRequest,
    launch_fingerprint: &str,
    launch_policy: &RecordedLaunchPolicy,
    effective_port_range: Option<PortRange>,
) -> Result<(Option<(ResultCache, String)>, Option<SingleRunOutcome>)> {
    check_result_cache_with_policy_range_and_mode(
        store,
        req,
        launch_fingerprint,
        launch_policy,
        effective_port_range,
        true,
    )
}

#[cfg(test)]
pub(crate) fn check_result_cache_with_policy(
    store: &RunStore,
    req: &RunRequest,
    launch_fingerprint: &str,
    launch_policy: &RecordedLaunchPolicy,
) -> Result<(Option<(ResultCache, String)>, Option<SingleRunOutcome>)> {
    let effective_port_range = resolve_effective_port_range(req, None)?;
    check_result_cache_with_policy_and_range(
        store,
        req,
        launch_fingerprint,
        launch_policy,
        effective_port_range,
    )
}

const SCRUB_ENV_PRESERVED_KEYS: &[&str] = &[
    "PATH",
    "JAVA_HOME",
    "VIRTUAL_ENV",
    "TMPDIR",
    "LD_LIBRARY_PATH",
    #[cfg(windows)]
    "SystemRoot",
    #[cfg(windows)]
    "COMSPEC",
    #[cfg(windows)]
    "PATHEXT",
];

fn is_excluded_inherited_cache_env_key(key: &std::ffi::OsStr) -> bool {
    let Some(s) = key.to_str() else {
        return false;
    };
    matches!(
        s,
        "REWIND_CONFIG"
            | "REWIND_PARENT_PID"
            | "REWIND_UNMANAGED_BLOCK_MS"
            | "REWIND_WALL_TIMEOUT_MS"
            | "REWIND_CLI_PROTOCOL_VERSION"
            | "REWIND_NO_CACHE"
            | "REWIND_KEEP_PROBES"
    ) || (cfg!(test)
        && matches!(
            s,
            "REWIND_CACHE_TEST_API_SECRET"
                | "REWIND_IMPORT_TEST_SECRET"
                | "REWIND_TEST_AMBIENT_API_TOKEN"
        ))
}

/// Deterministic digest of the effective inherited parent environment seen by the worker process.
///
/// When `req.perturbations.scrub_env` is enabled, hashes only the essential preserved variables
/// kept after `env_clear()`; otherwise hashes all inherited `std::env::vars_os()` entries except
/// per-process Rewind control variables overwritten by `apply_worker_env`.
pub fn effective_inherited_env_digest(req: &RunRequest) -> String {
    use sha2::{Digest, Sha256};

    let mut entries: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    if req.perturbations.scrub_env {
        for &key in SCRUB_ENV_PRESERVED_KEYS {
            if let Some(val) = std::env::var_os(key) {
                entries.insert(
                    key.as_bytes().to_vec(),
                    val.as_encoded_bytes().to_vec(),
                );
            }
        }
    } else {
        for (k, v) in std::env::vars_os() {
            if is_excluded_inherited_cache_env_key(&k) {
                continue;
            }
            entries.insert(
                k.as_encoded_bytes().to_vec(),
                v.as_encoded_bytes().to_vec(),
            );
        }
    }

    let mut h = Sha256::new();
    h.update(b"rewind-inherited-env-v1\0");
    h.update([u8::from(req.perturbations.scrub_env)]);
    h.update((entries.len() as u64).to_le_bytes());
    for (k, v) in &entries {
        h.update((k.len() as u64).to_le_bytes());
        h.update(k);
        h.update((v.len() as u64).to_le_bytes());
        h.update(v);
    }
    if req.runtime == RuntimeKind::Jvm && !req.perturbations.scrub_env {
        for &key in JVM_TOOL_OPTIONS_ENV_KEYS {
            if let Some(val_bytes) = entries.get(key.as_bytes()) {
                let val = String::from_utf8_lossy(val_bytes);
                if !val.trim().is_empty() {
                    h.update(b"jvm_tool_opt_refs\0");
                    h.update(key.as_bytes());
                    h.update(b"\0");
                    let tokens = crate::hash::parse_java_env_options_tokens(&val);
                    let mut audit = crate::hash::inspect_jvm_tokens_external_inputs(
                        &tokens, None, false, true,
                    );
                    crate::hash::feed_jvm_audit_into_hasher(&mut h, &audit);
                    audit.symlink_entries.sort();
                    audit.symlink_entries.dedup();
                    for (label, target_info) in &audit.symlink_entries {
                        h.update(b"symlink\0");
                        h.update(label.as_bytes());
                        h.update(b"\0");
                        h.update(target_info.as_bytes());
                        h.update(b"\0");
                    }
                }
            }
        }
    }
    format!("sha256:{}", hex::encode(h.finalize()))
}

pub(crate) fn check_result_cache_with_policy_and_range(
    store: &RunStore,
    req: &RunRequest,
    launch_fingerprint: &str,
    launch_policy: &RecordedLaunchPolicy,
    effective_port_range: Option<PortRange>,
) -> Result<(Option<(ResultCache, String)>, Option<SingleRunOutcome>)> {
    check_result_cache_with_policy_range_and_mode(
        store,
        req,
        launch_fingerprint,
        launch_policy,
        effective_port_range,
        false,
    )
}

fn check_result_cache_with_policy_range_and_mode(
    store: &RunStore,
    req: &RunRequest,
    launch_fingerprint: &str,
    launch_policy: &RecordedLaunchPolicy,
    effective_port_range: Option<PortRange>,
    warm_pool: bool,
) -> Result<(Option<(ResultCache, String)>, Option<SingleRunOutcome>)> {
    if req.mode != RunMode::Check
        || req.debug
        || req.no_cache
        || req.port_isolation
        || is_no_cache_env()
        || crate::hash::is_uncacheable_inputs_hash(&req.inputs_hash)
        || crate::hash::is_uncacheable_inputs_hash(launch_fingerprint)
        || req.forced_step.is_some()
        || req.forced_tid.is_some()
        || req.record_branch_points
        || !req.perturbations.fault_specs.is_empty()
        || req.perturbations.clock_epoch_ms.is_some()
        || !ambient_execution_override_entries(req).is_empty()
    {
        return Ok((None, None));
    }

    let (virtual_cpus, timezone, locale) = normalize_run_env_defaults(req);
    let inherited_env_digest = effective_inherited_env_digest(req);
    let cache = ResultCache::for_store_dir(store.root());
    let cache_key = compute_cache_key(&CacheKeyInput {
        inputs_hash: &req.inputs_hash,
        target: &req.target,
        strategy: req.strategy,
        seed: req.seed,
        depth: req.depth,
        max_steps: req.max_steps,
        timeout_virtual_ns: req.timeout_virtual_ns,
        perturbations: &req.perturbations,
        runtime_version: &req.runtime_version,
        // Version of the CLI that finalizes and classifies runs; the worker build itself is in
        // `inputs_hash` (JVM agent-jar digest) or the adapter's launch fingerprint (Python).
        agent_version: option_env!("CARGO_PKG_VERSION").unwrap_or("0.1.0"),
        runtime: req.runtime,
        target_kind: &req.target_kind,
        preempt_on: &req.preempt_on,
        granularity: &req.granularity,
        virtual_cpus,
        timezone: &timezone,
        locale: &locale,
        detect_external_io: req.detect_external_io,
        fail_on_external_io: req.fail_on_external_io,
        fault_inject: &req.fault_inject,
        pct_horizon: req.pct_horizon,
        conflict_sites: &req.conflict_sites,
        first_concurrent_step: req.first_concurrent_step,
        last_concurrent_step: req.last_concurrent_step,
        pass_fast: req.pass_fast,
        warm_pool,
        unmanaged_block_ms: req.unmanaged_block_ms,
        wall_timeout_ms: effective_wall_timeout_ms(req.wall_timeout_ms),
        port_isolation: req.port_isolation,
        port_range_base: req.port_range_base,
        port_range_size: req.port_range_size,
        port_range_start: effective_port_range.map(|r| r.start),
        port_range_end: effective_port_range.map(|r| r.end),
        netns: req.netns,
        snapshot: &req.snapshot,
        launch_fingerprint,
        inherited_env_digest: &inherited_env_digest,
    });

    let Some(cached) = cache.get(&cache_key) else {
        return Ok((Some((cache, cache_key)), None));
    };
    if cached.target_reached == Some(false) || cached.valid_completion == Some(false) {
        return Ok((Some((cache, cache_key)), None));
    }

    // A hit carries the same replay artifacts as the run it stands for: the cache-owned,
    // digest-verified schedule (and events, unless it was a pass-fast pass that never wrote
    // them). Anything missing or corrupt is a miss, so the run is executed instead.
    let Some(schedule_bytes) = cache.load_object(&cached.schedule_object) else {
        return Ok((Some((cache, cache_key)), None));
    };
    let events_bytes = match cached.events_object.as_deref() {
        Some(digest) => match cache.load_object(digest) {
            Some(bytes) if compute_event_hash(&bytes) == cached.event_hash => Some(bytes),
            _ => return Ok((Some((cache, cache_key)), None)),
        },
        None => None,
    };

    let base_id = base_run_id_for_req_with_policy(req, launch_policy);
    let (run_id, run_dir) = store.allocate_run_dir(&base_id)?;
    let abs_run_dir = fs::canonicalize(&run_dir).unwrap_or_else(|_| run_dir.clone());
    let materialized = fs::write(abs_run_dir.join("schedule.bin"), &schedule_bytes).and_then(|()| {
        match &events_bytes {
            Some(bytes) => fs::write(abs_run_dir.join("events.jsonl"), bytes),
            None => Ok(()),
        }
    });
    if materialized.is_err() {
        let _ = store.delete_run(&run_id);
        return Ok((Some((cache, cache_key)), None));
    }
    let record = RunRecord {
        format_version: 1,
        run_id,
        runtime: req.runtime,
        runtime_version: req.runtime_version.clone(),
        target: req.target.clone(),
        command: expand_rewind_argfiles_in_command(&cached.command),
        inputs_hash: req.inputs_hash.clone(),
        strategy: req.strategy,
        seed: req.seed,
        depth: req.depth,
        max_steps: req.max_steps,
        timeout_virtual_ns: req.timeout_virtual_ns,
        parent_run_id: None,
        fork_from_step: None,
        status: RunStatus::Pass,
        exit_code: 0,
        steps: cached.steps,
        virtual_time_ns: cached.virtual_time_ns,
        event_count: cached.event_count,
        event_hash: cached.event_hash,
        failure: None,
        started_at_utc: Utc::now().to_rfc3339(),
        duration_ms: 0,
        detect_external_io: req.detect_external_io,
        fail_on_external_io: req.fail_on_external_io,
        fault_inject: req.fault_inject.clone(),
        granularity: req.granularity.clone(),
        virtual_cpus,
        timezone,
        locale,
        replayable: Some(true),
        unmanaged_threads_observed: None,
        unmanaged_thread_names: None,
        target_reached: cached.target_reached,
        target_name: cached.target_name,
        target_entry: cached.target_entry,
        assertion_entry: cached.assertion_entry,
        causal_boundary_reached: cached.causal_boundary_reached,
        valid_completion: cached.valid_completion,
        first_blocker: None,
        fault_telemetry: None,
        perturbation_induced: None,
        perturbation_kind: None,
        signature_matched: None,
        matched_signature: None,
        perturbations: PerturbationConfig {
            preempt_on: (!req.preempt_on.is_empty()).then(|| req.preempt_on.clone()),
            target_kind: (!req.target_kind.is_empty()).then(|| req.target_kind.clone()),
            calibration: run_calibration_of(req),
            ..req.perturbations.clone()
        },
    };
    store.write_run_record(&abs_run_dir, &record)?;
    let outcome = SingleRunOutcome {
        record,
        first_concurrent_step: cached.first_concurrent_step,
        last_concurrent_step: cached.last_concurrent_step,
        conflict_sites: cached.conflict_sites,
        cache_hit: true,
    };
    Ok((Some((cache, cache_key)), Some(outcome)))
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn prepare_run(store: &RunStore, req: &RunRequest) -> Result<PreparedRun> {
    prepare_run_with_port_range(store, req, None)
}

/// Resolve a fork parent's step count for `from_step` bounds validation.
///
/// Uses `run.json`'s explicit `"steps"` field unconditionally whenever present (even when `0`).
/// Only derives the count from `schedule.bin` when legacy `run.json` metadata omits `"steps"`.
pub fn resolve_fork_parent_steps(parent: Option<&RunRecord>, parent_dir: &Path) -> Option<u64> {
    let run_json_path = parent_dir.join("run.json");
    if let Ok(raw) = fs::read_to_string(&run_json_path) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(steps) = val.get("steps").and_then(|v| v.as_u64()) {
                return Some(steps);
            }
            let sched_path = parent_dir.join("schedule.bin");
            let from_sched = if sched_path.is_file() {
                crate::schedule::Schedule::read_from_file(&sched_path)
                    .map(|s| s.steps.len() as u64)
                    .unwrap_or(0)
            } else {
                0
            };
            return Some(from_sched);
        }
    }
    parent.map(|p| p.steps)
}

/// Validate that `from_step` does not exceed the fork parent's total recorded steps.
pub fn validate_fork_from_step(parent_run_id: &str, from_step: u64, total_steps: u64) -> Result<()> {
    if from_step > total_steps {
        anyhow::bail!(
            "fork step {from_step} exceeds parent run {parent_run_id}'s total steps ({total_steps})"
        );
    }
    Ok(())
}

pub(crate) fn resolve_effective_port_range(
    req: &RunRequest,
    allocated_range: Option<PortRange>,
) -> Result<Option<PortRange>> {
    if req.port_isolation {
        Ok(Some(match allocated_range {
            Some(r) => r,
            None => compute_port_range_for_attempt(req.port_range_base, req.port_range_size, 0)?,
        }))
    } else {
        Ok(None)
    }
}

pub(crate) fn prepare_run_with_port_range(
    store: &RunStore,
    req: &RunRequest,
    allocated_range: Option<PortRange>,
) -> Result<PreparedRun> {
    prepare_run_with_port_range_and_policy(
        store,
        req,
        allocated_range,
        &RecordedLaunchPolicy::default(),
    )
}

pub(crate) fn prepare_run_with_port_range_and_policy(
    store: &RunStore,
    req: &RunRequest,
    allocated_range: Option<PortRange>,
    launch_policy: &RecordedLaunchPolicy,
) -> Result<PreparedRun> {
    if let RunMode::Fork {
        parent_run_id,
        parent_dir,
        from_step,
    } = &req.mode
    {
        if let Some(total_steps) = resolve_fork_parent_steps(None, parent_dir) {
            validate_fork_from_step(parent_run_id, *from_step, total_steps)?;
        }
    }
    // Refuse unimplemented snapshot modes (criu, vm) and invalid explicit turbo prefixes before a
    // run directory is allocated or anything is launched.
    crate::snapshot::ensure_mode_supported(req.snapshot.mode)?;
    let checked_turbo_override = match (req.snapshot.mode, req.snapshot.turbo_prefix_until_step) {
        (crate::snapshot::SnapshotMode::Turbo, Some(k)) if k > 0 => {
            let (parent_dir, fork_from) = match &req.mode {
                RunMode::Fork {
                    parent_dir,
                    from_step,
                    ..
                } => (Some(parent_dir), Some(*from_step)),
                RunMode::Replay { parent_dir, .. } => (Some(parent_dir), None),
                RunMode::Check => (None, None),
            };
            let parent_len = parent_dir
                .map(|d| d.join("schedule.bin"))
                .filter(|p| p.is_file())
                .map(|p| {
                    crate::schedule::Schedule::read_from_file(&p).map(|sch| sch.steps.len() as u64)
                })
                .transpose()?;
            Some(crate::snapshot::check_turbo_prefix_override(
                k,
                parent_len,
                fork_from,
                req.forced_step,
            )?)
        }
        _ => None,
    };
    let effective_range = resolve_effective_port_range(req, allocated_range)?;

    let base_id = base_run_id_for_req_with_policy(req, launch_policy);
    let (run_id, run_dir) = store.allocate_run_dir(&base_id)?;
    let abs_run_dir = fs::canonicalize(&run_dir).unwrap_or_else(|_| run_dir.clone());

    let (mode_str, fork_from_step, parent_run_id, parent_schedule_path, parent_events_path) =
        match &req.mode {
            RunMode::Check => ("run".to_string(), None, None, None, None),
            RunMode::Replay {
                parent_run_id,
                parent_dir,
            } => {
                let abs_parent = fs::canonicalize(parent_dir).unwrap_or_else(|_| parent_dir.clone());
                (
                    "replay".to_string(),
                    None,
                    Some(parent_run_id.clone()),
                    Some(abs_parent.join("schedule.bin").to_string_lossy().into_owned()),
                    Some(abs_parent.join("events.jsonl").to_string_lossy().into_owned()),
                )
            }
            RunMode::Fork {
                parent_run_id,
                parent_dir,
                from_step,
            } => {
                let abs_parent = fs::canonicalize(parent_dir).unwrap_or_else(|_| parent_dir.clone());
                (
                    "fork".to_string(),
                    Some(*from_step),
                    Some(parent_run_id.clone()),
                    Some(abs_parent.join("schedule.bin").to_string_lossy().into_owned()),
                    Some(abs_parent.join("events.jsonl").to_string_lossy().into_owned()),
                )
            }
        };

    let (replay_reseed_after_step, replay_seed_override) = match &req.mode {
        RunMode::Replay { parent_dir, .. } => {
            let parent_rec = fs::read_to_string(parent_dir.join("run.json"))
                .ok()
                .and_then(|raw| serde_json::from_str::<RunRecord>(&raw).ok());
            match parent_rec {
                Some(rec) if rec.fork_from_step.is_some() => (rec.fork_from_step, Some(rec.seed)),
                _ => (None, None),
            }
        }
        RunMode::Check | RunMode::Fork { .. } => (None, None),
    };

    let (virtual_cpus, timezone, locale) = normalize_run_env_defaults(req);
    let effective_pass_fast = req.pass_fast && req.mode == RunMode::Check && !req.debug;

    let mut worker_config = WorkerConfig {
        run_id: run_id.clone(),
        run_dir: abs_run_dir.to_string_lossy().into_owned(),
        mode: mode_str,
        strategy: req.strategy,
        seed: replay_seed_override.unwrap_or(req.seed),
        depth: req.depth,
        max_steps: req.max_steps,
        timeout_virtual_ns: req.timeout_virtual_ns,
        fork_from_step,
        parent_schedule_path,
        parent_events_path,
        target: req.target.clone(),
        target_kind: req.target_kind.clone(),
        preempt_on: req.preempt_on.clone(),
        debug: req.debug,
        unmanaged_block_ms: req.unmanaged_block_ms,
        detect_external_io: req.detect_external_io,
        fail_on_external_io: req.fail_on_external_io,
        fault_inject: req.fault_inject.clone(),
        granularity: req.granularity.clone(),
        virtual_cpus,
        timezone: timezone.clone(),
        locale: locale.clone(),
        clock_chaos: req.perturbations.clock_chaos,
        clock_epoch: req.perturbations.clock_epoch,
        clock_epoch_preset: req.perturbations.clock_epoch,
        listdir_shuffle: req.perturbations.listdir_shuffle,
        hermetic_fs: req.perturbations.hermetic_fs,
        fail_on_unhermetic_fs: req.perturbations.fail_on_unhermetic_fs,
        scrub_env: req.perturbations.scrub_env,
        gc_chaos: req.perturbations.gc_chaos,
        test_order_seed: req.perturbations.test_order_seed,
        check_state_leak: req.perturbations.check_state_leak,
        detect_subprocess: req.perturbations.detect_subprocess,
        detect_lock_cycles: req.perturbations.detect_lock_cycles,
        detect_races: req.perturbations.detect_races,
        check_resource_leaks: req.perturbations.check_resource_leaks,
        cancel_chaos: req.perturbations.cancel_chaos,
        seed_entropy: req.perturbations.seed_entropy,
        spurious_wakeups: req.perturbations.spurious_wakeups,
        stale_reads: req.perturbations.stale_reads,
        timeout_chaos: req.perturbations.timeout_chaos,
        interrupt_chaos: req.perturbations.interrupt_chaos,
        collection_shuffle: req.perturbations.collection_shuffle,
        check_static_mutation: req.perturbations.check_static_mutation,
        detect_port_leaks: req.perturbations.detect_port_leaks,
        detect_check_then_act: req.perturbations.detect_check_then_act,
        detect_fragile_asserts: req.perturbations.detect_fragile_asserts,
        shuffle_classpath: req.perturbations.shuffle_classpath,
        step_cost_ns: req.perturbations.step_cost_ns,
        sleep_jitter_pct: req.perturbations.sleep_jitter_pct,
        fail_on_unmanaged: req.perturbations.fail_on_unmanaged,
        unmanaged_policy: req.perturbations.unmanaged_policy,
        executor_descriptors: req.perturbations.executor_descriptors.clone(),
        queue_delay_max_ms: req.perturbations.queue_delay_max_ms,
        fault_specs: req.perturbations.fault_specs.clone(),
        sql_row_shuffle: req.perturbations.sql_row_shuffle,
        detect_fs_case_mismatch: req.perturbations.detect_fs_case_mismatch,
        check_obstruction_freedom: req.perturbations.check_obstruction_freedom,
        tz_chaos: req.perturbations.tz_chaos,
        locale_chaos: req.perturbations.locale_chaos,
        fs_chaos: req.perturbations.fs_chaos,
        dns_chaos: req.perturbations.dns_chaos,
        net_record: req.perturbations.net_record,
        net_replay: req.perturbations.net_replay,
        propagate_children: req.perturbations.propagate_children,
        port_isolation: req.port_isolation,
        port_range_start: effective_range.map(|r| r.start),
        port_range_end: effective_range.map(|r| r.end),
        pass_fast: effective_pass_fast,
        first_concurrent_step: req.first_concurrent_step,
        last_concurrent_step: req.last_concurrent_step,
        pct_horizon: req.pct_horizon,
        conflict_sites: req.conflict_sites.clone(),
        forced_step: req.forced_step,
        forced_tid: req.forced_tid,
        record_branch_points: req.record_branch_points,
        turbo_prefix_until_step: None,
        protocol_version: Some(CLI_PROTOCOL_VERSION),
    };

    let prefix_end = match &req.mode {
        RunMode::Fork { from_step, .. } => Some(match req.forced_step {
            Some(fs) => (*from_step).min(fs.saturating_sub(1)),
            None => *from_step,
        }),
        _ => None,
    };
    crate::snapshot::backend_for_mode(req.snapshot.mode).prepare_worker_config(
        &mut worker_config,
        prefix_end,
        req.snapshot.threshold_steps,
    )?;
    if req.snapshot.mode == crate::snapshot::SnapshotMode::Turbo
        && worker_config.turbo_prefix_until_step.is_none()
    {
        worker_config.turbo_prefix_until_step = checked_turbo_override;
    }

    Ok(PreparedRun {
        run_id,
        abs_run_dir,
        worker_config,
        parent_run_id,
        fork_from_step,
        replay_reseed_after_step,
        effective_pass_fast,
        virtual_cpus,
        timezone,
        locale,
    })
}

fn is_assertion_or_timeout_failure(f: &FailureInfo) -> bool {
    let kind_lower = f.kind.to_ascii_lowercase();
    if matches!(
        kind_lower.as_str(),
        "timing_margin"
            | "assertion"
            | "assertion_error"
            | "assertion_failed"
            | "timeout"
            | "virtual_timeout"
    ) {
        return true;
    }
    if kind_lower == "exception" {
        return f.message.contains("AssertionError")
            || f.message.contains("AssertionFailedError")
            || f.message.contains("TimeoutError")
            || f.message.contains("TimeoutException")
            || f.message.to_ascii_lowercase().contains("timed out");
    }
    false
}

pub(crate) fn worker_result_pass_contradiction(
    wr: &WorkerResult,
) -> Option<(&'static str, String)> {
    if wr.status != RunStatus::Pass {
        return None;
    }
    if wr.target_reached == Some(false) {
        return Some((
            "target_not_reached",
            "worker reported status='pass' with targetReached=false".to_string(),
        ));
    }
    if wr.target_entry == Some(false) {
        return Some((
            "target_not_reached",
            "worker reported status='pass' with targetEntry=false".to_string(),
        ));
    }
    if wr.valid_completion == Some(false) {
        return Some((
            "target_not_reached",
            "worker reported status='pass' with validCompletion=false".to_string(),
        ));
    }
    if let Some(blocker) = wr.first_blocker.as_ref() {
        return Some((
            "contradictory_pass",
            format!(
                "worker reported status='pass' with firstBlocker ({}): {}",
                blocker.phase, blocker.message
            ),
        ));
    }
    if let Some(f) = wr.failure.as_ref() {
        return Some((
            "contradictory_pass",
            format!(
                "worker reported status='pass' with failure {}: {}",
                f.kind, f.message
            ),
        ));
    }
    if wr.exit_code != 0 {
        return Some((
            "nonzero_exit",
            format!(
                "worker reported status='pass' with non-zero exitCode {}",
                wr.exit_code
            ),
        ));
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_worker_run(
    store: &RunStore,
    req: &RunRequest,
    prepared: PreparedRun,
    full_command: Vec<String>,
    started_at_utc: String,
    duration_ms: u64,
    worker_result: WorkerResult,
    cache_info: Option<(ResultCache, String)>,
) -> Result<SingleRunOutcome> {
    let full_command = expand_rewind_argfiles_in_command(&full_command);
    let PreparedRun {
        run_id,
        abs_run_dir,
        worker_config: _,
        parent_run_id,
        fork_from_step,
        replay_reseed_after_step: _,
        effective_pass_fast,
        virtual_cpus,
        timezone,
        locale,
    } = prepared;

    let pass_contradiction = worker_result_pass_contradiction(&worker_result);
    let mut status = worker_result.status;
    let mut exit_code = worker_result.exit_code;
    let mut steps = worker_result.steps;
    let mut failure = worker_result.failure;
    let is_wall_timeout = status == RunStatus::Timeout
        && failure.as_ref().is_some_and(|f| f.kind == "wall_timeout");

    let events_path = abs_run_dir.join("events.jsonl");
    let (events, event_count, event_hash, events_parsed) = if events_path.is_file() {
        match read_and_validate_events(&events_path) {
            Ok((evs, hash)) => {
                let count = evs.len() as u64;
                if status == RunStatus::Pass && evs.is_empty() && !is_wall_timeout {
                    status = RunStatus::Error;
                    if exit_code == 0 {
                        exit_code = 1;
                    }
                    steps = 0;
                    if failure.is_none() {
                        failure = Some(FailureInfo {
                            kind: "empty_trace".to_string(),
                            message: "worker reported status='pass' with an empty events.jsonl trace"
                                .to_string(),
                            step: None,
                            thread: None,
                            location: None,
                            deadlock: None,
                            divergence: None,
                        });
                    }
                }
                (evs, count, hash, true)
            }
            Err(e) => {
                if is_wall_timeout {
                    steps = 0;
                    (Vec::new(), 0, compute_event_hash(b""), false)
                } else {
                    status = RunStatus::Error;
                    exit_code = 1;
                    failure = Some(FailureInfo {
                        kind: "nonzero_exit".to_string(),
                        message: format!("canonical events validation failed: {e}"),
                        step: None,
                        thread: None,
                        location: None,
                        deadlock: None,
                        divergence: None,
                    });
                    (Vec::new(), 0, compute_event_hash(b""), false)
                }
            }
        }
    } else if effective_pass_fast
        && status == RunStatus::Pass
        && pass_contradiction.is_none()
        && worker_result
            .event_hash
            .as_deref()
            .is_some_and(crate::evidence::has_non_empty_trace_hash)
        && worker_result.event_count.is_some_and(|cnt| cnt > 0)
    {
        let h = worker_result
            .event_hash
            .as_deref()
            .expect("checked by is_some_and");
        let cnt = worker_result.event_count.expect("checked by is_some_and");
        (Vec::new(), cnt, h.to_string(), false)
    } else if is_wall_timeout {
        steps = 0;
        (Vec::new(), 0, compute_event_hash(b""), false)
    } else {
        if status == RunStatus::Error && steps == 0 {
            let mut combined = failure
                .as_ref()
                .map(|f| f.message.clone())
                .unwrap_or_default();
            let log_tail = read_worker_log_tail(&abs_run_dir);
            if !log_tail.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&log_tail);
            }
            if looks_like_harness_bootstrap_failure(&combined) {
                status = RunStatus::HarnessError;
            }
        }

        if status == RunStatus::HarnessError {
            if exit_code == 0 {
                exit_code = 1;
            }
            steps = 0;
            if failure.is_none() {
                let log_tail = read_worker_log_tail(&abs_run_dir);
                let message = if log_tail.is_empty() {
                    "worker failed with harness error before producing events.jsonl".to_string()
                } else {
                    format!("worker failed with harness error: {log_tail}")
                };
                failure = Some(FailureInfo {
                    kind: "harness_error".to_string(),
                    message,
                    step: None,
                    thread: None,
                    location: None,
                    deadlock: None,
                    divergence: None,
                });
            }
        } else if status == RunStatus::UnmanagedError
            && failure
                .as_ref()
                .is_some_and(|f| f.kind == "instrumentation_abort")
        {
            if exit_code == 0 {
                exit_code = 1;
            }
            steps = 0;
        } else if status == RunStatus::Fail
            && worker_result.assertion_entry == Some(true)
            && failure
                .as_ref()
                .is_some_and(|f| f.kind == "assertion_failure")
        {
            if exit_code == 0 {
                exit_code = 1;
            }
            steps = 0;
        } else if status == RunStatus::Pass && pass_contradiction.is_some() {
            let (kind, msg) = pass_contradiction
                .as_ref()
                .expect("checked by is_some");
            status = if failure
                .as_ref()
                .is_some_and(crate::schema::is_harness_error_failure)
            {
                RunStatus::HarnessError
            } else {
                RunStatus::Error
            };
            if exit_code == 0 {
                exit_code = 1;
            }
            steps = 0;
            if failure.is_none() {
                failure = Some(FailureInfo {
                    kind: (*kind).to_string(),
                    message: msg.clone(),
                    step: None,
                    thread: None,
                    location: None,
                    deadlock: None,
                    divergence: None,
                });
            }
        } else if status == RunStatus::Pass
            && effective_pass_fast
            && (worker_result.event_hash.is_some() || worker_result.event_count.is_some())
        {
            status = RunStatus::Error;
            if exit_code == 0 {
                exit_code = 1;
            }
            steps = 0;
            if failure.is_none() {
                failure = Some(FailureInfo {
                    kind: "empty_trace".to_string(),
                    message: "worker reported status='pass' in pass-fast mode without a non-empty trace hash and positive event count".to_string(),
                    step: None,
                    thread: None,
                    location: None,
                    deadlock: None,
                    divergence: None,
                });
            }
        } else {
            status = RunStatus::Error;
            if exit_code == 0 {
                exit_code = 1;
            }
            steps = 0;
            if failure.is_none() {
                let log_tail = read_worker_log_tail(&abs_run_dir);
                let message = if log_tail.is_empty() {
                    "worker exited without producing events.jsonl".to_string()
                } else {
                    format!("worker exited without producing events.jsonl: {log_tail}")
                };
                failure = Some(FailureInfo {
                    kind: "missing_events".to_string(),
                    message,
                    step: None,
                    thread: None,
                    location: None,
                    deadlock: None,
                    divergence: None,
                });
            }
        }
        (Vec::new(), 0, compute_event_hash(b""), false)
    };

    if status == RunStatus::Pass {
        if let Some((kind, msg)) = pass_contradiction {
            status = if failure
                .as_ref()
                .is_some_and(crate::schema::is_harness_error_failure)
            {
                RunStatus::HarnessError
            } else {
                RunStatus::Error
            };
            if exit_code == 0 {
                exit_code = 1;
            }
            if failure.is_none() {
                failure = Some(FailureInfo {
                    kind: kind.to_string(),
                    message: msg,
                    step: None,
                    thread: None,
                    location: None,
                    deadlock: None,
                    divergence: None,
                });
            }
        }
    }

    if req.debug {
        let sched_bin = abs_run_dir.join("schedule.bin");
        if sched_bin.is_file() {
            if let Ok(schedule) = Schedule::read_from_file(&sched_bin) {
                let txt = schedule.render_debug_txt(&run_id, req.strategy, req.depth);
                let _ = fs::write(abs_run_dir.join("schedule.txt"), txt);
            }
        }
    }

    match &req.mode {
        RunMode::Check => {}
        RunMode::Replay {
            parent_run_id: _,
            parent_dir,
        } => {
            if !matches!(status, RunStatus::Error | RunStatus::HarnessError | RunStatus::Timeout) {
                let parent_json = fs::read_to_string(parent_dir.join("run.json"))?;
                let parent_record: RunRecord = serde_json::from_str(&parent_json)?;
                if event_hash != parent_record.event_hash {
                    let parent_events_file = parent_dir.join("events.jsonl");
                    let div = if parent_events_file.is_file() {
                        let parent_events = cached_parent_events(&parent_events_file)?;
                        find_replay_divergence(&parent_events, &events).unwrap_or_else(|| {
                            DivergenceInfo {
                                step: 0,
                                expected: parent_record.event_hash.clone(),
                                actual: event_hash.clone(),
                            }
                        })
                    } else {
                        DivergenceInfo {
                            step: 0,
                            expected: parent_record.event_hash.clone(),
                            actual: event_hash.clone(),
                        }
                    };
                    status = RunStatus::Divergence;
                    exit_code = 2;
                    failure = Some(FailureInfo {
                        kind: "divergence".to_string(),
                        message: format!(
                            "replay diverged at step {} (expected {}, actual {})",
                            div.step, div.expected, div.actual
                        ),
                        step: Some(div.step),
                        thread: None,
                        location: None,
                        deadlock: None,
                        divergence: Some(div),
                    });
                }
            }
        }
        RunMode::Fork {
            parent_run_id: _,
            parent_dir,
            from_step,
        } => {
            let effective_prefix_end = match req.forced_step {
                Some(fs) => (*from_step).min(fs.saturating_sub(1)),
                None => *from_step,
            };
            if !matches!(status, RunStatus::Error | RunStatus::HarnessError | RunStatus::Timeout)
                && effective_prefix_end > 0
            {
                let parent_events_file = parent_dir.join("events.jsonl");
                if parent_events_file.is_file() {
                    let parent_events = cached_parent_events(&parent_events_file)?;
                    if let Some(div) =
                        verify_fork_prefix(&parent_events, &events, effective_prefix_end)
                    {
                        status = RunStatus::Divergence;
                        exit_code = 2;
                        failure = Some(FailureInfo {
                            kind: "divergence".to_string(),
                            message: format!(
                                "fork prefix diverged at step {} before handoff step {}",
                                div.step, from_step
                            ),
                            step: Some(div.step),
                            thread: None,
                            location: None,
                            deadlock: None,
                            divergence: Some(div),
                        });
                    }
                }
            }
        }
    }

    // Under step-cost dilation a virtual-time timeout or assertion failure is only a *suspected*
    // timing margin (no paired control run proves it): keep the original failure kind and tag the
    // suspicion (`perturbation_kind = "step_cost"`) after tagging below. A `--max-steps` budget
    // stop is never a timing margin.
    let step_cost_suspect = req.perturbations.step_cost_ns.unwrap_or(0) > 0
        && !is_wall_timeout
        && match status {
            RunStatus::Timeout => !failure
                .as_ref()
                .is_some_and(crate::schema::is_step_budget_exhausted_failure),
            RunStatus::Fail => failure.as_ref().is_some_and(is_assertion_or_timeout_failure),
            _ => false,
        };

    let non_replayable = worker_result.replayable == Some(false)
        || worker_result.had_unmanaged
        || events.iter().any(|ev| ev.kind == EventKind::Unmanaged);

    let (inferred_first, inferred_last) = if events_parsed {
        infer_concurrent_step_window(&events)
    } else {
        (None, None)
    };
    let first_concurrent_step = worker_result.first_concurrent_step.or(inferred_first);
    let last_concurrent_step = worker_result.last_concurrent_step.or(inferred_last);
    let conflict_sites = if events_parsed {
        extract_conflict_sites(&events)
    } else {
        Vec::new()
    };

    let mut record = RunRecord {
        format_version: 1,
        run_id,
        runtime: req.runtime,
        runtime_version: req.runtime_version.clone(),
        target: req.target.clone(),
        command: full_command,
        inputs_hash: req.inputs_hash.clone(),
        strategy: req.strategy,
        seed: req.seed,
        depth: req.depth,
        max_steps: req.max_steps,
        timeout_virtual_ns: req.timeout_virtual_ns,
        parent_run_id,
        fork_from_step,
        status,
        exit_code,
        steps,
        virtual_time_ns: worker_result.virtual_time_ns,
        event_count,
        event_hash,
        failure,
        started_at_utc,
        duration_ms,
        detect_external_io: req.detect_external_io,
        fail_on_external_io: req.fail_on_external_io,
        fault_inject: req.fault_inject.clone(),
        granularity: req.granularity.clone(),
        virtual_cpus,
        timezone,
        locale,
        replayable: Some(!non_replayable),
        unmanaged_threads_observed: worker_result.unmanaged_threads_observed,
        unmanaged_thread_names: worker_result.unmanaged_thread_names.clone(),
        target_reached: worker_result.target_reached,
        target_name: worker_result.target_name.clone(),
        target_entry: worker_result.target_entry,
        assertion_entry: worker_result.assertion_entry,
        causal_boundary_reached: worker_result.causal_boundary_reached,
        valid_completion: worker_result.valid_completion,
        first_blocker: worker_result.first_blocker.clone(),
        fault_telemetry: worker_result.fault_telemetry.clone().or_else(|| {
            crate::schema::FaultTelemetry::read_from_run_dir(&abs_run_dir)
                .ok()
                .flatten()
        }),
        perturbation_induced: None,
        perturbation_kind: None,
        signature_matched: None,
        matched_signature: None,
        perturbations: PerturbationConfig {
            preempt_on: (!req.preempt_on.is_empty()).then(|| req.preempt_on.clone()),
            target_kind: (!req.target_kind.is_empty()).then(|| req.target_kind.clone()),
            calibration: run_calibration_of(req),
            ..req.perturbations.clone()
        },
    };

    crate::schema::tag_perturbation_and_signature(&mut record, None, None);
    if step_cost_suspect && record.perturbation_induced != Some(true) {
        record.perturbation_induced = Some(true);
        record.perturbation_kind = Some("step_cost".to_string());
    }

    store.write_run_record(&abs_run_dir, &record)?;
    if let Some(gaps) = worker_result.instrumentation_gaps.as_ref() {
        crate::coverage::note_run_gaps(&record.run_id, &abs_run_dir, gaps);
    }

    if let Some((cache, cache_key)) = cache_info {
        let _ = admit_pass(
            &cache,
            cache_key,
            &PassEvidence {
                record: &record,
                run_dir: &abs_run_dir,
                events: events_parsed.then_some(events.as_slice()),
                worker_had_unmanaged: worker_result.had_unmanaged,
                worker_had_external_io: worker_result.had_external_io,
                // A cached pass would replay without its coverage gaps.
                instrumentation_complete: worker_result.instrumentation_gaps.is_none(),
                fault_specs_empty: req.perturbations.fault_specs.is_empty(),
                pass_fast: effective_pass_fast,
                first_concurrent_step,
                last_concurrent_step,
                conflict_sites: &conflict_sites,
            },
        );
    }

    Ok(SingleRunOutcome {
        record,
        first_concurrent_step,
        last_concurrent_step,
        conflict_sites,
        cache_hit: false,
    })
}

fn serialize_worker_config_json(
    worker_config: &WorkerConfig,
    replay_reseed_after_step: Option<u64>,
    clock_epoch_ms: Option<i64>,
) -> Result<String> {
    let mut val = serde_json::to_value(worker_config)?;
    if let Some(obj) = val.as_object_mut() {
        if let Some(step) = replay_reseed_after_step {
            obj.insert(
                "replayReseedAfterStep".to_string(),
                serde_json::Value::from(step),
            );
        }
        if let Some(epoch_ms) = clock_epoch_ms {
            obj.insert(
                "clockEpochMs".to_string(),
                serde_json::Value::from(epoch_ms),
            );
        }
    }
    Ok(serde_json::to_string_pretty(&val)?)
}

pub(crate) fn build_effective_launch_policy(
    req: &RunRequest,
    effective_port_range: Option<PortRange>,
    adapter_policy: &RecordedLaunchPolicy,
    effective_empty_home: bool,
    effective_empty_path: bool,
) -> RecordedLaunchPolicy {
    let (port_range_base, port_range_size) = match effective_port_range {
        Some(r) if r.end >= r.start => (
            Some(r.start),
            Some(r.end.saturating_sub(r.start).saturating_add(1)),
        ),
        _ => (
            req.port_range_base.or(adapter_policy.port_range_base),
            req.port_range_size.or(adapter_policy.port_range_size),
        ),
    };
    let target_kind = (!req.target_kind.trim().is_empty())
        .then(|| req.target_kind.trim().to_string())
        .or_else(|| adapter_policy.target_kind.clone());
    let preempt_on = (!req.preempt_on.trim().is_empty())
        .then(|| req.preempt_on.trim().to_string())
        .or_else(|| adapter_policy.preempt_on.clone());
    RecordedLaunchPolicy {
        target_kind,
        preempt_on,
        unmanaged_block_ms: (req.unmanaged_block_ms > 0)
            .then_some(req.unmanaged_block_ms)
            .or(adapter_policy.unmanaged_block_ms),
        conflict_sites: if !req.conflict_sites.is_empty() {
            req.conflict_sites.clone()
        } else {
            adapter_policy.conflict_sites.clone()
        },
        pct_horizon: req.pct_horizon.or(adapter_policy.pct_horizon),
        first_concurrent_step: req
            .first_concurrent_step
            .or(adapter_policy.first_concurrent_step),
        last_concurrent_step: req
            .last_concurrent_step
            .or(adapter_policy.last_concurrent_step),
        clock_epoch_ms: req
            .perturbations
            .clock_epoch_ms
            .or(adapter_policy.clock_epoch_ms),
        port_isolation: req.port_isolation || adapter_policy.port_isolation,
        port_range_base,
        port_range_size,
        netns: req.netns || adapter_policy.netns,
        no_warm_pool: req.no_warm_pool
            || adapter_policy.no_warm_pool
            || effective_empty_home
            || effective_empty_path
            || req.netns,
        empty_home: effective_empty_home,
        empty_path: effective_empty_path,
    }
}

pub(crate) fn apply_adapter_policy_to_request(
    req: &mut RunRequest,
    adapter_policy: &RecordedLaunchPolicy,
) {
    if adapter_policy.port_isolation && !req.port_isolation {
        req.port_isolation = true;
    }
    if req.port_range_base.is_none() {
        req.port_range_base = adapter_policy.port_range_base;
    }
    if req.port_range_size.is_none() {
        req.port_range_size = adapter_policy.port_range_size;
    }
    if (req.unmanaged_block_ms == 2000 || req.unmanaged_block_ms == 0)
        && adapter_policy.unmanaged_block_ms.is_some()
    {
        req.unmanaged_block_ms = adapter_policy.unmanaged_block_ms.unwrap_or(2000);
    }
    if req.conflict_sites.is_empty() && !adapter_policy.conflict_sites.is_empty() {
        req.conflict_sites = adapter_policy.conflict_sites.clone();
    }
    if req.pct_horizon.is_none() {
        req.pct_horizon = adapter_policy.pct_horizon;
    }
    if req.first_concurrent_step.is_none() {
        req.first_concurrent_step = adapter_policy.first_concurrent_step;
    }
    if req.last_concurrent_step.is_none() {
        req.last_concurrent_step = adapter_policy.last_concurrent_step;
    }
    if req.perturbations.clock_epoch_ms.is_none() {
        req.perturbations.clock_epoch_ms = adapter_policy.clock_epoch_ms;
    }
    if adapter_policy.netns {
        req.netns = true;
        req.no_warm_pool = true;
    }
    if adapter_policy.no_warm_pool {
        req.no_warm_pool = true;
    }
}

pub(crate) fn env_var_is_empty(env: &[(String, String)], key: &str) -> bool {
    env.iter()
        .rev()
        .find(|(k, _)| k == key)
        .is_some_and(|(_, v)| v.is_empty())
}

pub(crate) fn persist_effective_launch_policy(
    run_dir: &Path,
    req: &RunRequest,
    effective_port_range: Option<PortRange>,
    adapter_policy: &RecordedLaunchPolicy,
    env: &[(String, String)],
) -> Result<()> {
    let effective_empty_home = adapter_policy.empty_home || env_var_is_empty(env, "HOME");
    let effective_empty_path = adapter_policy.empty_path || env_var_is_empty(env, "PATH");
    let persisted_policy = build_effective_launch_policy(
        req,
        effective_port_range,
        adapter_policy,
        effective_empty_home,
        effective_empty_path,
    );
    let policy_path = run_dir.join(LAUNCH_POLICY_FILENAME);
    let policy_json = serde_json::to_string_pretty(&persisted_policy)?;
    fs::write(&policy_path, policy_json)
        .with_context(|| format!("failed to write {}", policy_path.display()))
}

fn execute_single_run_once(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
    allocated_range: Option<PortRange>,
) -> Result<SingleRunOutcome> {
    let mut resolved_req = resolve_ambient_execution_overrides(req);
    let adapter_policy = adapter.launch_policy_override();
    apply_adapter_policy_to_request(&mut resolved_req, &adapter_policy);
    let req = &resolved_req;
    let effective_port_range = resolve_effective_port_range(req, allocated_range)?;
    let (cache_info, cached_outcome) = check_result_cache_with_policy_and_range(
        store,
        req,
        &adapter.launch_fingerprint(req),
        &adapter_policy,
        effective_port_range,
    )?;
    if let Some(outcome) = cached_outcome {
        let run_dir = store.root().join(&outcome.record.run_id);
        if run_dir.is_dir() {
            let _ = persist_effective_launch_policy(
                &run_dir,
                req,
                effective_port_range,
                &adapter_policy,
                &[],
            );
        }
        return Ok(outcome);
    }

    let prepared = prepare_run_with_port_range_and_policy(
        store,
        req,
        effective_port_range,
        &adapter_policy,
    )?;
    let config_path = prepared.abs_run_dir.join(".worker_config.json");
    fs::write(
        &config_path,
        serialize_worker_config_json(
            &prepared.worker_config,
            prepared.replay_reseed_after_step,
            req.perturbations.clock_epoch_ms,
        )?,
    )
    .with_context(|| format!("failed to write {}", config_path.display()))?;

    #[allow(unused_mut)]
    let mut worker_cmd = adapter.build_command(req, &prepared.abs_run_dir, &config_path)?;
    persist_effective_launch_policy(
        &prepared.abs_run_dir,
        req,
        effective_port_range,
        &adapter_policy,
        &worker_cmd.env,
    )?;
    if matches!(
        req.snapshot.mode,
        crate::snapshot::SnapshotMode::Criu | crate::snapshot::SnapshotMode::Vm
    ) {
        let spec = crate::snapshot::SnapshotCommandSpec {
            program: worker_cmd.program.clone(),
            args: worker_cmd.args.clone(),
            env: worker_cmd.env.clone(),
            cwd: worker_cmd.cwd.clone(),
        };
        let workspace_dir = worker_cmd.cwd.as_deref().unwrap_or_else(|| Path::new("."));
        let prepared_cmd = crate::snapshot::backend_for_mode(req.snapshot.mode).prepare_command(
            &spec,
            workspace_dir,
            &req.snapshot,
            &crate::jdk_toolchain::default_toolchains_root(),
        )?;
        worker_cmd.program = prepared_cmd.program;
        worker_cmd.args = prepared_cmd.args;
        worker_cmd.env = prepared_cmd.env;
        worker_cmd.cwd = prepared_cmd.cwd;
    }
    #[cfg(target_os = "linux")]
    if req.netns {
        wrap_worker_command_for_netns(&mut worker_cmd);
    }

    let mut raw_full_command = Vec::with_capacity(1 + worker_cmd.args.len());
    raw_full_command.push(worker_cmd.program.clone());
    raw_full_command.extend(worker_cmd.args.iter().cloned());
    // Expand ephemeral `@rewind-*.args` files before process teardown/cleanup so persisted
    // run/cache records carry durable `-cp <classpath>` while the spawned JVM still uses `@argfile`.
    let full_command = expand_rewind_argfiles_in_command(&raw_full_command);

    let stdout_file = File::create(prepared.abs_run_dir.join("stdout.log"))?;
    let stderr_file = File::create(prepared.abs_run_dir.join("stderr.log"))?;

    let wall_timeout_ms = effective_wall_timeout_ms(req.wall_timeout_ms);
    let started_at_utc = Utc::now().to_rfc3339();
    let timer = Instant::now();

    let mut cmd = Command::new(&worker_cmd.program);
    cmd.args(&worker_cmd.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    apply_worker_env(&mut cmd, req, &prepared.worker_config, &worker_cmd, &config_path);
    if let Some(cwd) = &worker_cmd.cwd {
        cmd.current_dir(cwd);
    }

    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let spawn_wait = match cmd.spawn() {
        Ok(child) => {
            let mut guard = ChildKillGuard::from_group_leader(child);
            // The worker's own watchdog fires at `wall_timeout_ms` and reports where it was stuck; the
            // CLI's kill is the backstop after a grace that covers the worker's bounded flush.
            let kill_after_ms =
                wall_timeout_ms.saturating_add(watchdog_kill_grace_ms(wall_timeout_ms));
            Ok(guard.wait_with_timeout(std::time::Duration::from_millis(kill_after_ms))?)
        }
        Err(e) => Err(e),
    };
    let duration_ms = timer.elapsed().as_millis() as u64;

    let result_path = prepared.abs_run_dir.join(".worker_result.json");
    let verdict_before_timeout = matches!(spawn_wait, Ok(WaitOutcome::TimedOut))
        .then(|| read_failed_worker_result(&result_path))
        .flatten();
    let worker_result: WorkerResult = match spawn_wait {
        Ok(WaitOutcome::TimedOut) if verdict_before_timeout.is_some() => {
            verdict_before_timeout.expect("checked by guard")
        }
        Ok(WaitOutcome::TimedOut) => WorkerResult {
            status: RunStatus::Timeout,
            exit_code: 124,
            steps: 0,
            virtual_time_ns: 0,
            event_count: None,
            event_hash: None,
            failure: Some(FailureInfo {
                kind: "wall_timeout".to_string(),
                message: format!("worker exceeded wall-clock timeout of {wall_timeout_ms}ms"),
                step: None,
                thread: None,
                location: None,
                deadlock: None,
                divergence: None,
            }),
            first_concurrent_step: None,
            last_concurrent_step: None,
            had_unmanaged: false,
            had_external_io: false,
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
            instrumentation_gaps: None,
        },
        Ok(WaitOutcome::Exited(status)) => match fs::read_to_string(&result_path) {
            Ok(result_text) => match serde_json::from_str::<WorkerResult>(&result_text) {
                Ok(mut parsed) => {
                    if parsed.status == RunStatus::Pass && !status.success() {
                        if is_watchdog_wall_timeout_exit(status.code(), duration_ms, wall_timeout_ms)
                        {
                            watchdog_wall_timeout_worker_result(wall_timeout_ms)
                        } else {
                            let exit_desc = status
                                .code()
                                .map(|c| c.to_string())
                                .unwrap_or_else(|| "signal".to_string());
                            let code = status.code().filter(|&c| c != 0).unwrap_or(1);
                            parsed.status = RunStatus::Error;
                            parsed.exit_code = code;
                            if parsed.failure.is_none() {
                                parsed.failure = Some(FailureInfo {
                                    kind: "nonzero_exit".to_string(),
                                    message: format!(
                                        "worker reported status='pass' in .worker_result.json but process exited with {exit_desc}"
                                    ),
                                    step: None,
                                    thread: None,
                                    location: None,
                                    deadlock: None,
                                    divergence: None,
                                });
                            }
                            parsed
                        }
                    } else {
                        parsed
                    }
                }
                Err(e) => harness_error_worker_result(
                    1,
                    "harness_protocol_error",
                    format!("invalid .worker_result.json: {e}"),
                ),
            },
            Err(_) => {
                let raw_code = status.code().unwrap_or(1);
                let code = if raw_code == 0 { 1 } else { raw_code };
                let log_tail = read_worker_log_tail(&prepared.abs_run_dir);
                let logs_full = read_worker_logs_bounded(&prepared.abs_run_dir);
                let msg = if log_tail.is_empty() {
                    format!("worker exited with status {raw_code} without .worker_result.json")
                } else {
                    format!("worker exited with status {raw_code}: {log_tail}")
                };
                if is_watchdog_wall_timeout_exit(status.code(), duration_ms, wall_timeout_ms) {
                    watchdog_wall_timeout_worker_result(wall_timeout_ms)
                } else if crate::schema::looks_like_instrumentation_linkage_corruption(&logs_full) {
                    WorkerResult {
                        status: RunStatus::UnmanagedError,
                        exit_code: code,
                        steps: 0,
                        virtual_time_ns: 0,
                        event_count: None,
                        event_hash: None,
                        failure: Some(FailureInfo {
                            kind: "instrumentation_abort".to_string(),
                            message: msg.clone(),
                            step: None,
                            thread: None,
                            location: None,
                            deadlock: None,
                            divergence: None,
                        }),
                        first_concurrent_step: None,
                        last_concurrent_step: None,
                        had_unmanaged: false,
                        had_external_io: false,
                        replayable: Some(false),
                        unmanaged_threads_observed: None,
                        unmanaged_thread_names: None,
                        target_reached: None,
                        target_name: None,
                        target_entry: None,
                        assertion_entry: None,
                        causal_boundary_reached: None,
                        valid_completion: Some(false),
                        first_blocker: Some(crate::schema::BlockerInfo {
                            phase: "instrumentation".to_string(),
                            class_name: None,
                            exception_type: Some("LinkageError".to_string()),
                            message: log_tail,
                            stack_top: None,
                        }),
                        fault_telemetry: None,
                        instrumentation_gaps: None,
                    }
                } else if crate::schema::looks_like_test_framework_assertion_failure(&logs_full) {
                    WorkerResult {
                        status: RunStatus::Fail,
                        exit_code: code,
                        steps: 0,
                        virtual_time_ns: 0,
                        event_count: None,
                        event_hash: None,
                        failure: Some(FailureInfo {
                            kind: "assertion_failure".to_string(),
                            message: log_tail,
                            step: None,
                            thread: None,
                            location: None,
                            deadlock: None,
                            divergence: None,
                        }),
                        first_concurrent_step: None,
                        last_concurrent_step: None,
                        had_unmanaged: false,
                        had_external_io: false,
                        replayable: Some(false),
                        unmanaged_threads_observed: None,
                        unmanaged_thread_names: None,
                        target_reached: Some(true),
                        target_name: None,
                        target_entry: Some(true),
                        assertion_entry: Some(true),
                        causal_boundary_reached: None,
                        valid_completion: Some(true),
                        first_blocker: None,
                        fault_telemetry: None,
                        instrumentation_gaps: None,
                    }
                } else {
                    harness_error_worker_result(code, "harness_missing_result", msg)
                }
            }
        },
        Err(e) => match fs::read_to_string(&result_path) {
            Ok(result_text) => match serde_json::from_str(&result_text) {
                Ok(parsed) => parsed,
                Err(parse_err) => harness_error_worker_result(
                    1,
                    "harness_protocol_error",
                    format!("invalid .worker_result.json: {parse_err}"),
                ),
            },
            Err(_) => harness_error_worker_result(
                1,
                "harness_spawn_failed",
                format!("failed to spawn worker '{}': {e}", worker_cmd.program),
            ),
        },
    };

    let _ = fs::remove_file(&config_path);
    let _ = fs::remove_file(&result_path);

    finalize_worker_run(
        store,
        req,
        prepared,
        full_command,
        started_at_utc,
        duration_ms,
        worker_result,
        cache_info,
    )
}

pub(crate) fn execute_single_run_with_options(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
    allocated_range: Option<PortRange>,
    allow_port_retry: bool,
) -> Result<SingleRunOutcome> {
    let adapter_policy = adapter.launch_policy_override();
    if req.netns || adapter_policy.netns {
        validate_netns_support()?;
    }

    let outcome = execute_single_run_once(store, adapter, req, allocated_range)?;
    let effective_port_isolation = req.port_isolation || adapter_policy.port_isolation;
    if allow_port_retry && effective_port_isolation && is_bind_collision_outcome(&outcome.record) {
        let _ = store.delete_run(&outcome.record.run_id);
        let shifted_range = compute_port_range_for_attempt(
            req.port_range_base.or(adapter_policy.port_range_base),
            req.port_range_size.or(adapter_policy.port_range_size),
            1,
        )?;
        let mut retry_req = req.clone();
        apply_adapter_policy_to_request(&mut retry_req, &adapter_policy);
        retry_req.no_cache = true;
        return execute_single_run_once(store, adapter, &retry_req, Some(shifted_range));
    }
    Ok(outcome)
}

/// Execute a single run via `adapter` (or return a `ResultCache` hit) and return detailed metadata.
pub fn execute_single_run_detailed(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
) -> Result<SingleRunOutcome> {
    let port_iso = req.port_isolation || adapter.launch_policy_override().port_isolation;
    execute_single_run_with_options(store, adapter, req, None, port_iso)
}

pub fn execute_single_run(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
) -> Result<RunRecord> {
    Ok(execute_single_run_detailed(store, adapter, req)?.record)
}

fn is_non_validated_fork_prefix_op(op: &str) -> bool {
    op.starts_with("diag.")
        || matches!(
            op,
            "replay.reseed" | "pytest.item" | "step_cost.timing_margin"
        )
}

fn verify_fork_prefix(
    parent_events: &[CanonicalEvent],
    actual_events: &[CanonicalEvent],
    from_step: u64,
) -> Option<DivergenceInfo> {
    let in_prefix = |e: &&CanonicalEvent| {
        e.step >= 1 && e.step <= from_step && !is_non_validated_fork_prefix_op(&e.op)
    };
    let (_shared, div) = schedule_divergence_iter(
        parent_events.iter().filter(in_prefix),
        actual_events.iter().filter(in_prefix),
    );
    div
}

const WORKER_LOG_SCAN_MAX_BYTES: usize = 32 * 1024;

fn read_bounded_log_text(path: &Path, max_bytes: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    let len = meta.len();
    if len == 0 {
        return String::new();
    }
    let to_read = (len as usize).min(max_bytes);
    if len > max_bytes as u64 {
        let _ = file.seek(SeekFrom::End(-(to_read as i64)));
    }
    let mut buf = Vec::with_capacity(to_read);
    if file.take(max_bytes as u64).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn read_worker_logs_bounded(run_dir: &Path) -> String {
    let stderr = read_bounded_log_text(&run_dir.join("stderr.log"), WORKER_LOG_SCAN_MAX_BYTES);
    let stdout = read_bounded_log_text(&run_dir.join("stdout.log"), WORKER_LOG_SCAN_MAX_BYTES);
    match (stderr.trim().is_empty(), stdout.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => stderr,
        (true, false) => stdout,
        (false, false) => format!("{stderr}\n{stdout}"),
    }
}

fn read_log_tail(path: &Path) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .filter(|l| !is_jvm_noise_line(l))
        .rev()
        .take(6)
        .collect();
    lines.into_iter().rev().collect::<Vec<_>>().join(" | ")
}

/// Well-known JVM launcher chatter that is never why a worker failed (F-FRAME-01); kept out of
/// failure messages so the real last line is shown.
fn is_jvm_noise_line(line: &str) -> bool {
    let l = line.trim();
    l.is_empty()
        || (l.contains("VM warning:") && l.contains("Sharing is only supported for boot loader classes"))
        || l.starts_with("Picked up JAVA_TOOL_OPTIONS")
        || l.starts_with("Picked up _JAVA_OPTIONS")
        || l.starts_with("Picked up JDK_JAVA_OPTIONS")
        || l.starts_with("WARNING: A Java agent has been loaded dynamically")
        || l.starts_with("WARNING: If a serviceability tool is in use")
        || l.starts_with("WARNING: If a serviceability tool is not in use")
        || l.starts_with("WARNING: Dynamic loading of agents will be disallowed")
}

fn read_worker_log_tail(run_dir: &Path) -> String {
    let stderr_tail = read_log_tail(&run_dir.join("stderr.log"));
    if !stderr_tail.is_empty() {
        return stderr_tail;
    }
    read_log_tail(&run_dir.join("stdout.log"))
}

#[derive(Clone, Debug)]
pub struct CheckBatchResult {
    pub records: Vec<RunRecord>,
    pub retained_passing: Vec<RunRecord>,
    pub failed_runs: Vec<RunRecord>,
}

impl CheckBatchResult {
    /// Summarize canonical [`OutcomeClass`] counts across all runs in this batch.
    pub fn outcome_breakdown(&self) -> OutcomeBreakdown {
        OutcomeBreakdown::from_records(&self.records)
    }
}

/// Infer the inclusive `(first, last)` step window where at least two threads are active.
pub fn infer_concurrent_step_window(events: &[CanonicalEvent]) -> (Option<u64>, Option<u64>) {
    let mut active: BTreeSet<&str> = BTreeSet::new();
    let mut first: Option<u64> = None;
    let mut last: Option<u64> = None;

    for ev in events {
        if matches!(ev.kind, EventKind::RunEnd) {
            continue;
        }
        if ev.kind == EventKind::ThreadEnd {
            if active.len() >= 2 {
                first.get_or_insert(ev.step);
                last = Some(ev.step);
            }
            if !ev.tid.is_empty() {
                active.remove(ev.tid.as_str());
            }
            continue;
        }
        if !ev.tid.is_empty() {
            active.insert(ev.tid.as_str());
        }
        if ev.kind == EventKind::ThreadCreate && !ev.res.is_empty() {
            active.insert(ev.res.as_str());
        }
        if active.len() >= 2 {
            first.get_or_insert(ev.step);
            last = Some(ev.step);
        }
    }

    (first, last)
}

/// Extract resource and source-location sites touched by at least two distinct threads
/// across memory and synchronization events, returned in sorted order.
pub fn extract_conflict_sites(events: &[CanonicalEvent]) -> Vec<String> {
    let mut sites: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for ev in events {
        if !matches!(
            ev.kind,
            EventKind::MemRead
                | EventKind::MemWrite
                | EventKind::SyncTry
                | EventKind::SyncAcquire
                | EventKind::SyncBlock
                | EventKind::SyncRelease
        ) || ev.tid.is_empty()
        {
            continue;
        }
        if !ev.res.is_empty() {
            sites.entry(ev.res.as_str()).or_default().insert(ev.tid.as_str());
        }
        if !ev.loc.is_empty() {
            sites.entry(ev.loc.as_str()).or_default().insert(ev.tid.as_str());
        }
    }
    sites
        .into_iter()
        .filter_map(|(site, tids)| (tids.len() >= 2).then(|| site.to_string()))
        .collect()
}

/// Ordered deterministic strategy portfolio used by `--strategy all` and `--all-deterministic`.
pub const DETERMINISTIC_PORTFOLIO: &[StrategyKind] = &[
    StrategyKind::Wakeup,
    StrategyKind::PctSync,
    StrategyKind::Conflict,
    StrategyKind::Starve,
    StrategyKind::Pct,
];

fn run_items_with_jobs<T, F>(items: Vec<T>, jobs: Option<usize>, run_one: F) -> Result<Vec<RunRecord>>
where
    T: Send,
    F: Fn(T) -> Result<RunRecord> + Sync + Send,
{
    match jobs {
        Some(1) => items.into_iter().map(run_one).collect::<Result<Vec<_>>>(),
        Some(n) if n > 1 => {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(n).build()?;
            pool.install(|| items.into_par_iter().map(run_one).collect::<Result<Vec<_>>>())
        }
        _ => items.into_par_iter().map(run_one).collect::<Result<Vec<_>>>(),
    }
}

/// Effective calibration `req` hands to its worker, as recorded in `run.json`.
fn run_calibration_of(req: &RunRequest) -> crate::schema::RunCalibration {
    crate::schema::RunCalibration::from_parts(
        req.pct_horizon,
        &req.conflict_sites,
        req.first_concurrent_step,
        req.last_concurrent_step,
    )
}

fn calibrate_horizon_from_first(
    template_req: &RunRequest,
    first_rec: &RunRecord,
) -> Option<u64> {
    template_req.pct_horizon.or_else(|| {
        if first_rec.steps > 0 || first_rec.status.is_pass() {
            Some(first_rec.steps.max(8))
        } else {
            None
        }
    })
}

fn calibrate_conflict_sites_from_outcome(
    store: &RunStore,
    template_req: &RunRequest,
    first_outcome: &SingleRunOutcome,
) -> Vec<String> {
    if !template_req.conflict_sites.is_empty() {
        return template_req.conflict_sites.clone();
    }
    if !first_outcome.conflict_sites.is_empty() {
        return first_outcome.conflict_sites.clone();
    }
    let Ok((_, run_dir)) = store.resolve_run(&first_outcome.record.run_id) else {
        return Vec::new();
    };
    let Ok((events, _)) = store.read_run_events(&run_dir) else {
        return Vec::new();
    };
    extract_conflict_sites(&events)
}

/// Return `true` when environment variable `name` is set to `"1"`, `"true"`, or `"yes"` (case-insensitive).
pub fn env_is_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Return `true` when `REWIND_KEEP_PROBES` is truthy (`1`, `true`, `yes`).
pub fn keep_probes_enabled() -> bool {
    env_is_truthy("REWIND_KEEP_PROBES")
}

/// Process-wide test lock serializing tests that mutate or assert on `REWIND_KEEP_PROBES`.
#[cfg(test)]
pub(crate) static KEEP_PROBES_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Create a [`WarmWorkerPool`] when warm pooling is enabled and supported for `template_req`.
pub fn create_warm_pool_with_options(
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_runs: usize,
    jobs: Option<usize>,
    no_warm_pool: bool,
    verify_non_pass: bool,
) -> Result<Option<WarmWorkerPool>> {
    if num_runs <= 1
        || no_warm_pool
        || template_req.no_warm_pool
        || env_is_truthy("REWIND_NO_WARM_POOL")
        || template_req.debug
        || template_req.netns
        || matches!(
            template_req.snapshot.mode,
            crate::snapshot::SnapshotMode::Criu | crate::snapshot::SnapshotMode::Vm
        )
        || template_req.perturbations.scrub_env
        || template_req.perturbations.shuffle_classpath
    {
        return Ok(None);
    }
    if !adapter.supports_warm_pool(template_req) {
        return Ok(None);
    }
    if crate::hash::is_uncacheable_inputs_hash(&adapter.launch_fingerprint(template_req)) {
        return Ok(None);
    }
    let Some(server_cmd) = adapter.build_server_command(template_req)? else {
        return Ok(None);
    };
    let max_workers = jobs
        .filter(|&j| j > 0)
        .unwrap_or_else(rayon::current_num_threads)
        .max(1);
    Ok(Some(WarmWorkerPool::new(
        server_cmd,
        WarmWorkerPoolConfig {
            max_workers,
            verify_non_pass,
            wall_timeout_ms: effective_wall_timeout_ms(template_req.wall_timeout_ms),
            ..WarmWorkerPoolConfig::default()
        },
    )))
}

fn create_warm_pool_if_available(
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_seeds: u64,
    jobs: Option<usize>,
) -> Result<Option<WarmWorkerPool>> {
    create_warm_pool_with_options(
        adapter,
        template_req,
        usize::try_from(num_seeds).unwrap_or(usize::MAX),
        jobs,
        template_req.no_warm_pool,
        true,
    )
}

/// Execute `req` using `warm_pool` when provided, otherwise falling back to [`execute_single_run`].
pub fn execute_run_with_optional_warm_pool(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
    run_index: usize,
    warm_pool: Option<&WarmWorkerPool>,
) -> Result<RunRecord> {
    if let Some(pool) = warm_pool {
        Ok(pool.execute_run(store, adapter, req, run_index)?.record)
    } else {
        execute_single_run(store, adapter, req)
    }
}

fn run_batch_item_with_range(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
    run_index: usize,
    warm_pool: Option<&WarmWorkerPool>,
    allocated_range: Option<PortRange>,
) -> Result<SingleRunOutcome> {
    if let Some(pool) = warm_pool {
        pool.execute_run_with_port_range(store, adapter, req, run_index, allocated_range)
    } else {
        execute_single_run_with_options(store, adapter, req, allocated_range, false)
    }
}

fn run_batch_item(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
    run_index: usize,
    warm_pool: Option<&WarmWorkerPool>,
    port_allocator: Option<&PortRangeAllocator>,
) -> Result<SingleRunOutcome> {
    if req.port_isolation {
        if let Some(allocator) = port_allocator {
            let lease1 = allocator.acquire();
            let outcome = run_batch_item_with_range(
                store,
                adapter,
                req,
                run_index,
                warm_pool,
                Some(lease1.range()),
            )?;
            if is_bind_collision_outcome(&outcome.record) {
                let prev_block = lease1.block_idx();
                drop(lease1);
                let lease2 = allocator.acquire_shifted(prev_block);
                let _ = store.delete_run(&outcome.record.run_id);
                let mut retry_req = req.clone();
                retry_req.no_cache = true;
                return run_batch_item_with_range(
                    store,
                    adapter,
                    &retry_req,
                    run_index,
                    warm_pool,
                    Some(lease2.range()),
                );
            }
            return Ok(outcome);
        }
    }
    if let Some(pool) = warm_pool {
        pool.execute_run_with_port_range(store, adapter, req, run_index, None)
    } else {
        execute_single_run_with_options(store, adapter, req, None, req.port_isolation)
    }
}

pub const MAX_FULL_TRACES_PER_CLUSTER: usize = 2;
pub const BULKY_EVENTS_THRESHOLD_BYTES: u64 = 1024 * 1024;

/// Retain full `events.jsonl` traces for at most `max_full_per_cluster` representatives per
/// failure cluster, pruning bulky (`> bulky_threshold_bytes`) duplicate traces while keeping
/// `run.json` (and writing `.cluster_frames.json` if frame extraction required `events.jsonl`).
pub fn cap_redundant_cluster_traces(
    store: &RunStore,
    failed_runs: &[RunRecord],
    max_full_per_cluster: usize,
    bulky_threshold_bytes: u64,
) {
    let mut cluster_counts: std::collections::HashMap<(String, Vec<String>, String), usize> =
        std::collections::HashMap::new();
    for rec in failed_runs {
        let cluster_key = crate::cluster::compute_failure_cluster_key(store, rec, None);
        let count = cluster_counts.entry(cluster_key.clone()).or_insert(0);
        *count += 1;
        if *count <= max_full_per_cluster {
            continue;
        }
        let Ok((_, run_dir)) = store.resolve_run(&rec.run_id) else {
            continue;
        };
        let events_path = run_dir.join("events.jsonl");
        let Ok(meta) = fs::metadata(&events_path) else {
            continue;
        };
        if !events_path.is_file() || meta.len() <= bulky_threshold_bytes {
            continue;
        }
        if !cluster_key.1.is_empty()
            && crate::cluster::extract_top_frames_from_failure(rec.failure.as_ref()).is_empty()
        {
            if let Ok(bytes) = serde_json::to_vec(&cluster_key.1) {
                let _ = fs::write(run_dir.join(".cluster_frames.json"), bytes);
            }
        }
        let _ = fs::remove_file(&events_path);
    }
}

fn finalize_batch_records_with_options(
    store: &RunStore,
    mut records: Vec<RunRecord>,
    keep_passing: usize,
    debug: bool,
) -> CheckBatchResult {
    // Sort deterministically by seed order
    records.sort_by_key(|r| r.seed);

    let mut retained_passing = Vec::new();
    let mut failed_runs = Vec::new();

    for rec in &records {
        match classify_outcome(rec) {
            OutcomeClass::TargetPass => {
                if retained_passing.len() < keep_passing {
                    retained_passing.push(rec.clone());
                } else {
                    let _ = store.delete_run(&rec.run_id);
                }
            }
            OutcomeClass::TargetFailure => {
                failed_runs.push(rec.clone());
            }
            OutcomeClass::InstrumentationAbort
            | OutcomeClass::EnvironmentFailure
            | OutcomeClass::HarnessError
            | OutcomeClass::TargetNotReached
            | OutcomeClass::StepBudgetExhausted => {
                // Keep on disk for diagnostics, but exclude from retained_passing and failed_runs.
            }
        }
    }

    if !debug && !keep_probes_enabled() {
        cap_redundant_cluster_traces(
            store,
            &failed_runs,
            MAX_FULL_TRACES_PER_CLUSTER,
            BULKY_EVENTS_THRESHOLD_BYTES,
        );
    }

    CheckBatchResult {
        records,
        retained_passing,
        failed_runs,
    }
}

#[cfg(test)]
fn finalize_batch_records(
    store: &RunStore,
    records: Vec<RunRecord>,
    keep_passing: usize,
) -> CheckBatchResult {
    finalize_batch_records_with_options(store, records, keep_passing, false)
}

pub fn execute_check_batch(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_seeds: u64,
    jobs: Option<usize>,
    keep_passing: usize,
) -> Result<CheckBatchResult> {
    Ok(execute_check_batch_report(
        store,
        adapter,
        template_req,
        num_seeds,
        jobs,
        keep_passing,
        None,
        &[],
    )?
    .batch)
}

/// Seed of the canonical calibration run of every calibrated `check` batch.
///
/// The calibration (`pctHorizon`, conflict sites, concurrent step window) a `(seed, strategy)`
/// pair receives must not depend on where that pair sits in a batch, on which other pairs
/// (e.g. prior failures) share the batch, or on the batch's first seed. It is therefore always
/// derived from the run `(CALIBRATION_SEED, Pct)` in portfolio mode and
/// `(CALIBRATION_SEED, strategy)` otherwise.
pub const CALIBRATION_SEED: u64 = 0;

/// Strategies whose workers consume the batch calibration.
fn strategy_uses_calibration(strategy: StrategyKind) -> bool {
    matches!(
        strategy,
        StrategyKind::Pct
            | StrategyKind::PctSync
            | StrategyKind::Conflict
            | StrategyKind::Guided
            | StrategyKind::Surgical
    )
}

/// A prior failing run that `check --replay-failures-first` re-runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorFailingRun {
    pub seed: u64,
    pub strategy: StrategyKind,
    /// Run id of the newest prior failing run of this `(seed, strategy)` (empty if unknown).
    pub run_id: String,
    /// Event hash of that run (empty if unknown).
    pub event_hash: String,
}

/// What happened when a prior failing `(seed, strategy)` pair was re-run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorRerunOutcome {
    /// Target failure again, with the prior run's event hash (the same schedule).
    FailedAgainSameSchedule,
    /// Target failure again, but a different event hash (code or calibration changed).
    FailedAgainDifferentSchedule,
    /// The pair now passes.
    Passed,
    /// The re-run is not a valid product result (harness error, environment failure, ...).
    Invalid,
}

/// Per-pair report of a prior failure re-run.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PriorFailureRerun {
    pub seed: u64,
    pub strategy: StrategyKind,
    pub prior_run_id: String,
    pub prior_event_hash: String,
    pub new_run_id: String,
    pub new_event_hash: String,
    pub new_outcome_class: OutcomeClass,
    pub outcome: PriorRerunOutcome,
}

/// A calibration run of a `check` batch.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchCalibrationRun {
    pub run_id: String,
    pub seed: u64,
    pub strategy: StrategyKind,
    /// `true` when this `(seed, strategy)` was not part of the requested batch: the run is kept
    /// in the store but not counted in the batch records, breakdown or failures.
    pub auxiliary: bool,
    pub outcome_class: OutcomeClass,
    /// Calibration derived from this run and handed to the other calibrated runs.
    pub calibration: crate::schema::RunCalibration,
    /// Why the batch stopped after this run, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aborted_reason: Option<String>,
}

/// Provenance of a `check` batch: its calibration run(s) and prior-failure re-runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckBatchProvenance {
    pub calibration_runs: Vec<BatchCalibrationRun>,
    pub prior_failure_reruns: Vec<PriorFailureRerun>,
}

/// [`CheckBatchResult`] plus its [`CheckBatchProvenance`].
#[derive(Clone, Debug)]
pub struct CheckBatchReport {
    pub batch: CheckBatchResult,
    pub provenance: CheckBatchProvenance,
}

struct BatchCalibration {
    /// Calibration strategy; in portfolio mode the single `Pct` calibration serves every item.
    strategy: StrategyKind,
    pct_horizon: Option<u64>,
    conflict_sites: Vec<String>,
    first_concurrent_step: Option<u64>,
    last_concurrent_step: Option<u64>,
    /// Plan index when the calibration run IS a requested pair.
    plan_index: Option<usize>,
    record: RunRecord,
}

/// Run the canonical, uncalibrated calibration run `(CALIBRATION_SEED, strategy)` and derive the
/// calibration from it. Explicit template values (`pct_horizon`, `conflict_sites`, window) win.
#[allow(clippy::too_many_arguments)]
fn calibrate_batch(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    strategy: StrategyKind,
    plan_index: Option<usize>,
    plan_item_is_prior: bool,
    want_sites: bool,
    run_index: usize,
    warm_pool: Option<&WarmWorkerPool>,
    port_allocator: Option<&PortRangeAllocator>,
) -> Result<BatchCalibration> {
    let mut req = template_req.clone();
    req.seed = CALIBRATION_SEED;
    req.strategy = strategy;
    req.pass_fast = false;
    if plan_item_is_prior {
        req.no_cache = true;
    }
    let outcome = run_batch_item(store, adapter, &req, run_index, warm_pool, port_allocator)?;
    let pct_horizon = calibrate_horizon_from_first(template_req, &outcome.record);
    let conflict_sites = if want_sites {
        calibrate_conflict_sites_from_outcome(store, template_req, &outcome)
    } else {
        template_req.conflict_sites.clone()
    };
    Ok(BatchCalibration {
        strategy,
        pct_horizon,
        conflict_sites,
        first_concurrent_step: template_req
            .first_concurrent_step
            .or(outcome.first_concurrent_step),
        last_concurrent_step: template_req
            .last_concurrent_step
            .or(outcome.last_concurrent_step),
        plan_index,
        record: outcome.record,
    })
}

fn classify_prior_rerun(prior: &PriorFailingRun, rec: &RunRecord) -> PriorFailureRerun {
    let class = classify_outcome(rec);
    let outcome = match class {
        OutcomeClass::TargetFailure
            if !prior.event_hash.is_empty() && rec.event_hash == prior.event_hash =>
        {
            PriorRerunOutcome::FailedAgainSameSchedule
        }
        OutcomeClass::TargetFailure => PriorRerunOutcome::FailedAgainDifferentSchedule,
        OutcomeClass::TargetPass => PriorRerunOutcome::Passed,
        _ => PriorRerunOutcome::Invalid,
    };
    PriorFailureRerun {
        seed: prior.seed,
        strategy: prior.strategy,
        prior_run_id: prior.run_id.clone(),
        prior_event_hash: prior.event_hash.clone(),
        new_run_id: rec.run_id.clone(),
        new_event_hash: rec.event_hash.clone(),
        new_outcome_class: class,
        outcome,
    }
}

/// Execute a `check` batch: up to `num_seeds` prior failing pairs first (re-run with
/// `no_cache`, `pass_fast = false`), then fresh `(seed, strategy)` pairs from `template_req.seed`
/// (cycling `portfolio` when given). Calibrated strategies receive the calibration of the
/// canonical run `(CALIBRATION_SEED, Pct)` (portfolio) or `(CALIBRATION_SEED, strategy)`,
/// independent of plan order; when that pair is requested it is the calibration run itself,
/// otherwise the calibration run is auxiliary (stored, reported in the provenance, not counted).
/// If a calibration run is a harness error or does not reach the target and no prior pair is
/// requested, the batch stops and returns only the calibration run(s) with `aborted_reason`.
#[allow(clippy::too_many_arguments)]
pub fn execute_check_batch_report(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_seeds: u64,
    jobs: Option<usize>,
    keep_passing: usize,
    portfolio: Option<&[StrategyKind]>,
    prior_runs: &[PriorFailingRun],
) -> Result<CheckBatchReport> {
    if template_req.netns {
        validate_netns_support()?;
    }
    let port_allocator = if template_req.port_isolation {
        Some(PortRangeAllocator::new(
            template_req.port_range_base,
            template_req.port_range_size,
        )?)
    } else {
        None
    };
    let effective_jobs = match port_allocator.as_ref() {
        Some(alloc) => {
            let max_blocks = alloc.num_blocks().max(1);
            let requested = jobs
                .filter(|&j| j > 0)
                .unwrap_or_else(rayon::current_num_threads)
                .max(1);
            Some(requested.min(max_blocks))
        }
        None => jobs,
    };
    let finalize = |records: Vec<RunRecord>| {
        finalize_batch_records_with_options(store, records, keep_passing, template_req.debug)
    };

    if num_seeds == 0 {
        return Ok(CheckBatchReport {
            batch: finalize(Vec::new()),
            provenance: CheckBatchProvenance::default(),
        });
    }

    let total_target = usize::try_from(num_seeds).unwrap_or(usize::MAX);
    let active_portfolio = portfolio.filter(|s| !s.is_empty());

    let mut seen: HashSet<(u64, StrategyKind)> = HashSet::new();
    let mut plan: Vec<(u64, StrategyKind, Option<&PriorFailingRun>)> = Vec::new();
    for prior in prior_runs {
        if plan.len() >= total_target {
            break;
        }
        if seen.insert((prior.seed, prior.strategy)) {
            plan.push((prior.seed, prior.strategy, Some(prior)));
        }
    }
    let mut offset: u64 = 0;
    while plan.len() < total_target {
        let seed = template_req.seed.wrapping_add(offset);
        let strategy = match active_portfolio {
            Some(strategies) => {
                if num_seeds == 1 {
                    strategies[0]
                } else if offset == 0 {
                    StrategyKind::Pct
                } else {
                    strategies[((offset - 1) as usize) % strategies.len()]
                }
            }
            None => template_req.strategy,
        };
        offset = offset.wrapping_add(1);
        if seen.insert((seed, strategy)) {
            plan.push((seed, strategy, None));
        }
    }

    // Calibration strategies: one Pct calibration serves a whole portfolio; otherwise one per
    // distinct calibrated strategy in the plan (first-appearance order).
    let mut cal_strategies: Vec<StrategyKind> = Vec::new();
    if active_portfolio.is_some() {
        cal_strategies.push(StrategyKind::Pct);
    } else {
        for &(_, strategy, _) in &plan {
            if strategy_uses_calibration(strategy) && !cal_strategies.contains(&strategy) {
                cal_strategies.push(strategy);
            }
        }
    }
    let n_aux = cal_strategies
        .iter()
        .filter(|&&cs| !plan.iter().any(|&(s, st, _)| s == CALIBRATION_SEED && st == cs))
        .count();
    let has_prior = plan.iter().any(|(_, _, p)| p.is_some());

    let use_batch_warm_pool = match adapter.build_server_command(template_req) {
        Ok(Some(ref cmd)) => {
            let binds_hash_seed = template_req.runtime == RuntimeKind::Python
                && cmd.env.iter().any(|(k, _)| k == "PYTHONHASHSEED");
            if binds_hash_seed {
                // Only keep a warm Python fork server alive for the batch when >= 2 planned runs
                // share `template_req`'s startup PYTHONHASHSEED; cross-seed runs cannot reuse it.
                let tmpl_hs = SplitMix64::python_hash_seed(template_req.seed);
                let planned_matching = plan
                    .iter()
                    .filter(|&&(s, _, _)| SplitMix64::python_hash_seed(s) == tmpl_hs)
                    .count();
                let extra_matching = cal_strategies
                    .iter()
                    .filter(|&&cs| {
                        !plan
                            .iter()
                            .any(|&(s, st, _)| s == CALIBRATION_SEED && st == cs)
                            && SplitMix64::python_hash_seed(CALIBRATION_SEED) == tmpl_hs
                    })
                    .count();
                planned_matching + extra_matching > 1
            } else {
                true
            }
        }
        _ => false,
    };
    let warm_pool = if use_batch_warm_pool {
        create_warm_pool_if_available(
            adapter,
            template_req,
            (plan.len() + n_aux) as u64,
            effective_jobs,
        )?
    } else {
        None
    };

    let mut provenance = CheckBatchProvenance::default();
    let mut calibrations: Vec<BatchCalibration> = Vec::with_capacity(cal_strategies.len());
    let mut aux_index = plan.len();
    for &cs in &cal_strategies {
        let plan_index = plan
            .iter()
            .position(|&(s, st, _)| s == CALIBRATION_SEED && st == cs);
        let run_index = match plan_index {
            Some(i) => i,
            None => {
                aux_index += 1;
                aux_index - 1
            }
        };
        let want_sites =
            active_portfolio.is_some() || matches!(cs, StrategyKind::Conflict | StrategyKind::Guided);
        let cal = calibrate_batch(
            store,
            adapter,
            template_req,
            cs,
            plan_index,
            plan_index.is_some_and(|i| plan[i].2.is_some()),
            want_sites,
            run_index,
            warm_pool.as_ref(),
            port_allocator.as_ref(),
        )?;
        let class = classify_outcome(&cal.record);
        let abort = !has_prior
            && matches!(class, OutcomeClass::HarnessError | OutcomeClass::TargetNotReached);
        provenance.calibration_runs.push(BatchCalibrationRun {
            run_id: cal.record.run_id.clone(),
            seed: CALIBRATION_SEED,
            strategy: cs,
            auxiliary: plan_index.is_none(),
            outcome_class: class,
            calibration: crate::schema::RunCalibration::from_parts(
                cal.pct_horizon,
                &cal.conflict_sites,
                cal.first_concurrent_step,
                cal.last_concurrent_step,
            ),
            aborted_reason: abort.then(|| {
                format!(
                    "calibration run (seed {CALIBRATION_SEED}, {cs}) is {class:?}; nothing else in \
                     this batch can be trusted, so no further runs were executed"
                )
            }),
        });
        calibrations.push(cal);
        if abort {
            let records = calibrations.into_iter().map(|c| c.record).collect();
            return Ok(CheckBatchReport {
                batch: finalize(records),
                provenance,
            });
        }
    }

    let plan_len = plan.len();
    let mut slots: Vec<Option<RunRecord>> = vec![None; plan_len];
    for cal in &calibrations {
        if let Some(i) = cal.plan_index {
            slots[i] = Some(cal.record.clone());
        }
    }
    let rest: Vec<(usize, (u64, StrategyKind, bool))> = plan
        .iter()
        .enumerate()
        .filter(|(i, _)| slots[*i].is_none())
        .map(|(i, &(seed, strategy, prior))| (i, (seed, strategy, prior.is_some())))
        .collect();
    let rest_records = run_items_with_jobs(rest, effective_jobs, |(idx, (seed, strategy, is_prior))| {
        let mut req = template_req.clone();
        req.seed = seed;
        req.strategy = strategy;
        let cal = if active_portfolio.is_some() {
            calibrations.first()
        } else {
            calibrations.iter().find(|c| c.strategy == strategy)
        };
        if let Some(cal) = cal {
            req.pct_horizon = cal.pct_horizon;
            if active_portfolio.is_some()
                || matches!(strategy, StrategyKind::Conflict | StrategyKind::Guided)
            {
                req.conflict_sites = cal.conflict_sites.clone();
            }
            req.first_concurrent_step = cal.first_concurrent_step;
            req.last_concurrent_step = cal.last_concurrent_step;
        }
        if is_prior {
            req.no_cache = true;
            req.pass_fast = false;
        } else if plan_len > 1 && (cal.is_some() || idx > 0 || keep_passing == 0) {
            req.pass_fast = template_req.pass_fast || !template_req.debug;
        }
        let rec = run_batch_item(
            store,
            adapter,
            &req,
            idx,
            warm_pool.as_ref(),
            port_allocator.as_ref(),
        )?
        .record;
        Ok(rec)
    })?;
    // `run_items_with_jobs` preserves input order, so zip the records back into their slots.
    let mut rest_iter = rest_records.into_iter();
    for slot in slots.iter_mut() {
        if slot.is_none() {
            *slot = rest_iter.next();
        }
    }
    let records: Vec<RunRecord> = slots.into_iter().flatten().collect();

    for (&(_, _, prior), rec) in plan.iter().zip(&records) {
        if let Some(prior) = prior {
            provenance
                .prior_failure_reruns
                .push(classify_prior_rerun(prior, rec));
        }
    }

    Ok(CheckBatchReport {
        batch: finalize(records),
        provenance,
    })
}

/// Execute a batch of `check` runs, optionally cycling through a deterministic strategy portfolio.
///
/// When `portfolio` is `None`, behaves like [`execute_check_batch`]. When `portfolio` is
/// `Some(strategies)` and `num_seeds > 1`, the first seed runs with `StrategyKind::Pct` and the
/// remaining seeds cycle across `strategies`; every run is calibrated from the canonical
/// `(CALIBRATION_SEED, Pct)` run (see [`execute_check_batch_report`]).
pub fn execute_check_batch_portfolio(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_seeds: u64,
    jobs: Option<usize>,
    keep_passing: usize,
    portfolio: Option<&[StrategyKind]>,
) -> Result<CheckBatchResult> {
    Ok(execute_check_batch_report(
        store,
        adapter,
        template_req,
        num_seeds,
        jobs,
        keep_passing,
        portfolio,
        &[],
    )?
    .batch)
}

/// Return unique `(seed, strategy)` pairs from prior product test failures (`OutcomeClass::TargetFailure`)
/// for `(runtime, target)`, ordered newest-first and excluding `Replay` and `Fork` runs.
pub fn find_prior_failing_seed_strategies(
    store: &RunStore,
    runtime: RuntimeKind,
    target: &str,
    max_pairs: usize,
) -> Result<Vec<(u64, StrategyKind)>> {
    Ok(find_prior_failing_runs(store, runtime, target, max_pairs)?
        .into_iter()
        .map(|p| (p.seed, p.strategy))
        .collect())
}

/// Like [`find_prior_failing_seed_strategies`], but also returns the run id and event hash of the
/// newest failing run of each pair, so a re-run can be compared against it.
pub fn find_prior_failing_runs(
    store: &RunStore,
    runtime: RuntimeKind,
    target: &str,
    max_pairs: usize,
) -> Result<Vec<PriorFailingRun>> {
    if max_pairs == 0 {
        return Ok(Vec::new());
    }

    let records = store.list_runs(None, None, 0)?;
    let mut seen: HashSet<(u64, StrategyKind)> = HashSet::new();
    let mut pairs = Vec::new();

    for rec in records {
        if rec.runtime != runtime || rec.target != target {
            continue;
        }
        if classify_outcome(&rec) != OutcomeClass::TargetFailure {
            continue;
        }
        if matches!(rec.strategy, StrategyKind::Replay | StrategyKind::Fork)
            || rec.parent_run_id.is_some()
            || rec.fork_from_step.is_some()
        {
            continue;
        }
        if seen.insert((rec.seed, rec.strategy)) {
            pairs.push(PriorFailingRun {
                seed: rec.seed,
                strategy: rec.strategy,
                run_id: rec.run_id.clone(),
                event_hash: rec.event_hash.clone(),
            });
            if pairs.len() >= max_pairs {
                break;
            }
        }
    }

    Ok(pairs)
}

/// Execute a batch of `check` runs, prepending up to `num_seeds` prior `(seed, strategy)` pairs
/// (with `no_cache = true`) before filling remaining slots with fresh non-duplicate `(seed, strategy)` pairs.
/// See [`execute_check_batch_report`]; this wrapper has no prior run ids, so its re-runs cannot be
/// compared against the prior schedules.
#[allow(clippy::too_many_arguments)]
pub fn execute_check_batch_with_prior(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_seeds: u64,
    jobs: Option<usize>,
    keep_passing: usize,
    portfolio: Option<&[StrategyKind]>,
    prior_seeds: &[(u64, StrategyKind)],
) -> Result<CheckBatchResult> {
    let prior_runs: Vec<PriorFailingRun> = prior_seeds
        .iter()
        .map(|&(seed, strategy)| PriorFailingRun {
            seed,
            strategy,
            run_id: String::new(),
            event_hash: String::new(),
        })
        .collect();
    Ok(execute_check_batch_report(
        store,
        adapter,
        template_req,
        num_seeds,
        jobs,
        keep_passing,
        portfolio,
        &prior_runs,
    )?
    .batch)
}

fn is_valid_xml_1_0_char(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n'
            | '\r'
            | '\u{0020}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ if is_valid_xml_1_0_char(ch) => out.push(ch),
            _ => {}
        }
    }
    out
}

pub fn write_junit_xml(path: &Path, target: &str, records: &[RunRecord]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let total = records.len();
    let failures = records
        .iter()
        .filter(|r| matches!(r.status, RunStatus::Fail | RunStatus::Divergence))
        .count();
    let errors = records
        .iter()
        .filter(|r| {
            !r.status.is_pass()
                && !matches!(r.status, RunStatus::Fail | RunStatus::Divergence)
        })
        .count();
    let total_time_secs: f64 = records.iter().map(|r| r.duration_ms as f64 / 1000.0).sum();

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str(&format!(
        "<testsuites>\n  <testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" errors=\"{}\" time=\"{:.6}\">\n",
        xml_escape(target),
        total,
        failures,
        errors,
        total_time_secs
    ));

    for rec in records {
        let name = format!("{} [seed={}]", rec.target, rec.seed);
        let secs = rec.duration_ms as f64 / 1000.0;
        if rec.status.is_pass() {
            xml.push_str(&format!(
                "    <testcase classname=\"{}\" name=\"{}\" time=\"{:.6}\"/>\n",
                xml_escape(&rec.target),
                xml_escape(&name),
                secs
            ));
        } else {
            let tag = if matches!(rec.status, RunStatus::Fail | RunStatus::Divergence) {
                "failure"
            } else {
                "error"
            };
            let msg = rec
                .failure
                .as_ref()
                .map(|f| f.message.as_str())
                .unwrap_or("run failed");
            let kind = rec
                .failure
                .as_ref()
                .map(|f| f.kind.as_str())
                .unwrap_or("error");
            xml.push_str(&format!(
                "    <testcase classname=\"{}\" name=\"{}\" time=\"{:.6}\">\n",
                xml_escape(&rec.target),
                xml_escape(&name),
                secs
            ));
            xml.push_str(&format!(
                "      <{tag} message=\"{}\" type=\"{}\">runId={} status={} seed={} steps={}</{tag}>\n",
                xml_escape(msg),
                xml_escape(kind),
                xml_escape(&rec.run_id),
                rec.status,
                rec.seed,
                rec.steps
            ));
            xml.push_str("    </testcase>\n");
        }
    }

    xml.push_str("  </testsuite>\n</testsuites>\n");
    fs::write(path, xml).with_context(|| format!("failed to write JUnit XML {}", path.display()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::schema::DEFAULT_TIMEZONE;
    use tempfile::tempdir;

    struct ScriptedMockAdapter {
        diverge_on_replay: bool,
        diverge_on_fork_prefix: bool,
    }

    impl WorkerAdapter for ScriptedMockAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let diverge_replay_flag = if self.diverge_on_replay { "1" } else { "0" };
            let diverge_fork_flag = if self.diverge_on_fork_prefix { "1" } else { "0" };
            let script = format!(
                r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")

cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"x.py:1","res":"","detail":""}}
EOF

if [ "$mode" = "replay" ] && [ "{diverge_replay_flag}" = "1" ]; then
  echo '{{"step":2,"t":0,"tid":"T1","kind":"STEP","op":"line","loc":"x.py:99","res":"","detail":""}}' >> "$run_dir/events.jsonl"
elif [ "$mode" = "fork" ] && [ "{diverge_fork_flag}" = "1" ]; then
  # Change step 1 before handoff
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T1","kind":"STEP","op":"line","loc":"x.py:77","res":"","detail":""}}
{{"step":2,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"x.py:2","res":"","detail":""}}
EOF
else
  echo '{{"step":2,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"x.py:2","res":"","detail":""}}' >> "$run_dir/events.jsonl"
fi

if [ "$seed" -eq 3 ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":2,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"boom","step":2,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":0,"failure":null}}
EOF
  exit 0
fi
"#
            );

            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    fn test_req(mode: RunMode, seed: u64) -> RunRequest {
        RunRequest {
            runtime: RuntimeKind::Python,
            target: "x.py::test_fn".to_string(),
            mode,
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:abc".to_string(),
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
            no_cache: false,
            wall_timeout_ms: DEFAULT_WALL_TIMEOUT_MS,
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

    #[test]
    fn check_batch_retains_keep_passing_and_all_failures_and_writes_junit() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = ScriptedMockAdapter {
            diverge_on_replay: false,
            diverge_on_fork_prefix: false,
        };

        let batch = execute_check_batch(&store, &adapter, &test_req(RunMode::Check, 0), 5, Some(2), 1).unwrap();
        assert_eq!(batch.records.len(), 5);
        assert_eq!(batch.retained_passing.len(), 1);
        assert_eq!(batch.failed_runs.len(), 1);
        assert_eq!(batch.failed_runs[0].seed, 3);

        // Store should only contain 1 retained passing + 1 failing run
        let listed = store.list_runs(None, None, 50).unwrap();
        assert_eq!(listed.len(), 2);

        let junit_path = dir.path().join("junit.xml");
        write_junit_xml(&junit_path, "x.py::test_fn", &batch.records).unwrap();
        let xml = fs::read_to_string(&junit_path).unwrap();
        assert!(xml.contains("tests=\"5\" failures=\"1\""));
        assert!(xml.contains("boom"));
    }

    #[test]
    fn replay_exact_match_and_divergence_and_fork_prefix_check() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let ok_adapter = ScriptedMockAdapter {
            diverge_on_replay: false,
            diverge_on_fork_prefix: false,
        };
        let parent = execute_single_run(&store, &ok_adapter, &test_req(RunMode::Check, 3)).unwrap();
        assert_eq!(parent.status, RunStatus::Fail);
        let (_, parent_dir) = store.resolve_run(&parent.run_id).unwrap();

        // Exact replay matches eventHash
        let replay_ok = execute_single_run(
            &store,
            &ok_adapter,
            &test_req(
                RunMode::Replay {
                    parent_run_id: parent.run_id.clone(),
                    parent_dir: parent_dir.clone(),
                },
                3,
            ),
        )
        .unwrap();
        assert_eq!(replay_ok.event_hash, parent.event_hash);
        assert_ne!(replay_ok.status, RunStatus::Divergence);

        // Divergent replay reports Divergence
        let div_adapter = ScriptedMockAdapter {
            diverge_on_replay: true,
            diverge_on_fork_prefix: true,
        };
        let replay_div = execute_single_run(
            &store,
            &div_adapter,
            &test_req(
                RunMode::Replay {
                    parent_run_id: parent.run_id.clone(),
                    parent_dir: parent_dir.clone(),
                },
                3,
            ),
        )
        .unwrap();
        assert_eq!(replay_div.status, RunStatus::Divergence);
        assert_eq!(replay_div.exit_code, 2);

        // Fork prefix divergence reports Divergence
        let fork_div = execute_single_run(
            &store,
            &div_adapter,
            &test_req(
                RunMode::Fork {
                    parent_run_id: parent.run_id,
                    parent_dir,
                    from_step: 1,
                },
                10,
            ),
        )
        .unwrap();
        assert_eq!(fork_div.status, RunStatus::Divergence);
        assert_eq!(fork_div.exit_code, 2);
    }

    #[test]
    fn verify_fork_prefix_and_conflict_sites_match_cloning_reference() {
        fn ev(step: u64, tid: &str, kind: EventKind, loc: &str, res: &str) -> CanonicalEvent {
            CanonicalEvent {
                step,
                t: step * 10,
                tid: tid.to_string(),
                kind,
                op: "op".to_string(),
                loc: loc.to_string(),
                res: res.to_string(),
                detail: format!("d{step}"),
            }
        }
        // Pre-optimization implementations (clone both prefixes / clone String keys).
        fn ref_verify(p: &[CanonicalEvent], a: &[CanonicalEvent], from: u64) -> Option<DivergenceInfo> {
            let pp: Vec<CanonicalEvent> =
                p.iter().filter(|e| e.step >= 1 && e.step <= from).cloned().collect();
            let ap: Vec<CanonicalEvent> =
                a.iter().filter(|e| e.step >= 1 && e.step <= from).cloned().collect();
            crate::events::find_schedule_divergence(&pp, &ap).1
        }
        fn ref_sites(events: &[CanonicalEvent]) -> Vec<String> {
            let mut sites: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for ev in events {
                if !matches!(
                    ev.kind,
                    EventKind::MemRead
                        | EventKind::MemWrite
                        | EventKind::SyncTry
                        | EventKind::SyncAcquire
                        | EventKind::SyncBlock
                        | EventKind::SyncRelease
                ) || ev.tid.is_empty()
                {
                    continue;
                }
                for key in [&ev.res, &ev.loc] {
                    if !key.is_empty() {
                        sites.entry(key.clone()).or_default().insert(ev.tid.clone());
                    }
                }
            }
            sites.into_iter().filter_map(|(s, t)| (t.len() >= 2).then_some(s)).collect()
        }

        let base = vec![
            ev(0, "T0", EventKind::RunStart, "", ""),
            ev(1, "T1", EventKind::MemWrite, "A.java:1", "f:x"),
            ev(2, "T2", EventKind::MemRead, "A.java:2", "f:x"),
            ev(3, "T1", EventKind::SyncAcquire, "A.java:1", "lock:1"),
            ev(4, "T2", EventKind::SyncBlock, "B.java:9", "lock:1"),
            ev(5, "", EventKind::MemWrite, "A.java:2", "f:y"),
            ev(6, "T2", EventKind::Step, "A.java:1", "f:y"),
            ev(7, "T3", EventKind::MemWrite, "Z.java:1", "f:a"),
            ev(8, "T1", EventKind::RunEnd, "", ""),
        ];
        let mut tid_changed = base.clone();
        tid_changed[3].tid = "T9".to_string();
        let mut detail_only = base.clone();
        detail_only[2].detail = "ignored".to_string();
        detail_only[2].t = 999;
        let mut no_start = base.clone();
        no_start.remove(0);
        let variants = vec![
            base.clone(),
            tid_changed,
            detail_only,
            no_start,
            base[..4].to_vec(),
            base[..1].to_vec(),
            Vec::new(),
            base.iter().rev().cloned().collect(),
        ];
        for parent in &variants {
            for child in &variants {
                for from in [0, 1, 2, 3, 4, 7, 8, 100] {
                    assert_eq!(
                        verify_fork_prefix(parent, child, from),
                        ref_verify(parent, child, from),
                        "from={from}"
                    );
                }
            }
            assert_eq!(extract_conflict_sites(parent), ref_sites(parent));
        }
        assert_eq!(
            extract_conflict_sites(&base),
            vec!["f:x", "lock:1"]
        );
    }

    #[test]
    fn verify_fork_prefix_ignores_replay_reseed_at_from_step() {
        fn ev(
            step: u64,
            tid: &str,
            kind: EventKind,
            op: &str,
            loc: &str,
            res: &str,
        ) -> CanonicalEvent {
            CanonicalEvent {
                step,
                t: step * 10,
                tid: tid.to_string(),
                kind,
                op: op.to_string(),
                loc: loc.to_string(),
                res: res.to_string(),
                detail: String::new(),
            }
        }

        let from_step = 3;
        let parent = vec![
            ev(0, "T0", EventKind::RunStart, "start", "", ""),
            ev(1, "T1", EventKind::Step, "line", "app.py:10", ""),
            ev(2, "T2", EventKind::MemWrite, "mem.write", "app.py:20", "x"),
            ev(3, "T3", EventKind::SyncTry, "lock.acquire", "app.py:30", "lock:1"),
            ev(4, "T1", EventKind::MemRead, "mem.read", "app.py:12", "x"),
        ];

        // Extra `replay.reseed` emitted before the `from_step` event, plus divergence after `from_step`.
        let child_reseed_before = vec![
            ev(0, "T0", EventKind::RunStart, "start", "", ""),
            ev(1, "T1", EventKind::Step, "line", "app.py:10", ""),
            ev(2, "T2", EventKind::MemWrite, "mem.write", "app.py:20", "x"),
            ev(3, "T3", EventKind::Step, "replay.reseed", "", "seed=99"),
            ev(3, "T3", EventKind::SyncTry, "lock.acquire", "app.py:30", "lock:1"),
            ev(4, "T2", EventKind::Step, "line", "app.py:99", ""),
        ];
        assert_eq!(
            verify_fork_prefix(&parent, &child_reseed_before, from_step),
            None
        );

        // Extra `replay.reseed` emitted after the `from_step` event (and other non-validated ops),
        // plus divergence after `from_step`.
        let child_reseed_after = vec![
            ev(0, "T0", EventKind::RunStart, "start", "", ""),
            ev(1, "T1", EventKind::Step, "pytest.item", "app.py:1", ""),
            ev(1, "T1", EventKind::Step, "line", "app.py:10", ""),
            ev(2, "T2", EventKind::Step, "diag.note", "", ""),
            ev(2, "T2", EventKind::MemWrite, "mem.write", "app.py:20", "x"),
            ev(3, "T3", EventKind::SyncTry, "lock.acquire", "app.py:30", "lock:1"),
            ev(3, "T3", EventKind::Step, "replay.reseed", "", "seed=99"),
            ev(3, "T3", EventKind::Step, "step_cost.timing_margin", "", ""),
            ev(4, "T2", EventKind::Step, "line", "app.py:99", ""),
        ];
        assert_eq!(
            verify_fork_prefix(&parent, &child_reseed_after, from_step),
            None
        );

        // Genuine prefix divergence at `step <= from_step` alongside `replay.reseed` still fails.
        let child_diverges_at_2 = vec![
            ev(0, "T0", EventKind::RunStart, "start", "", ""),
            ev(1, "T1", EventKind::Step, "line", "app.py:10", ""),
            ev(2, "T9", EventKind::MemWrite, "mem.write", "app.py:20", "x"),
            ev(3, "T3", EventKind::Step, "replay.reseed", "", "seed=99"),
            ev(3, "T3", EventKind::SyncTry, "lock.acquire", "app.py:30", "lock:1"),
        ];
        let div = verify_fork_prefix(&parent, &child_diverges_at_2, from_step)
            .expect("genuine prefix divergence should still be reported");
        assert_eq!(div.step, 2);
    }

    struct CrashBeforeEventsAdapter {
        write_worker_result: bool,
        use_stdout: bool,
    }

    impl WorkerAdapter for CrashBeforeEventsAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let script = if self.write_worker_result {
                r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"error","exitCode":1,"steps":4,"virtualTimeNs":0,"failure":{"kind":"exception","message":"java.lang.ClassNotFoundException: com.example.Missing","step":null,"thread":null,"location":null,"deadlock":null,"divergence":null}}
EOF
exit 1
"#
            } else if self.use_stdout {
                r#"
echo "ImportError: cannot import name 'missing_target' from 'pkg'"
exit 1
"#
            } else {
                r#"
echo "Exception in thread main: java.lang.ClassNotFoundException: com.example.Missing" >&2
exit 1
"#
            };

            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script.to_string()],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn worker_crash_before_events_jsonl_synthesizes_clean_error_record() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        // Case 1: worker exits non-zero with stderr, no .worker_result.json, no events.jsonl
        let stderr_adapter = CrashBeforeEventsAdapter {
            write_worker_result: false,
            use_stdout: false,
        };
        let rec = execute_single_run(&store, &stderr_adapter, &test_req(RunMode::Check, 0)).unwrap();
        assert_eq!(rec.status, RunStatus::HarnessError);
        assert_eq!(rec.event_count, 0);
        assert_eq!(rec.steps, 0);
        assert_eq!(rec.event_hash, compute_event_hash(b""));
        let msg = rec.failure.as_ref().expect("failure info").message.as_str();
        assert!(msg.contains("ClassNotFoundException"), "unexpected msg: {msg}");

        // Case 2: worker writes .worker_result.json without events.jsonl
        let result_adapter = CrashBeforeEventsAdapter {
            write_worker_result: true,
            use_stdout: false,
        };
        let rec2 = execute_single_run(&store, &result_adapter, &test_req(RunMode::Check, 1)).unwrap();
        assert_eq!(rec2.status, RunStatus::Error);
        assert_eq!(rec2.event_count, 0);
        assert_eq!(rec2.steps, 0);
        assert_eq!(rec2.event_hash, compute_event_hash(b""));
        let msg2 = rec2.failure.as_ref().expect("failure info").message.as_str();
        assert!(msg2.contains("ClassNotFoundException"), "unexpected msg2: {msg2}");

        // Case 3: worker writes to stdout (empty stderr) without .worker_result.json or events.jsonl
        let stdout_adapter = CrashBeforeEventsAdapter {
            write_worker_result: false,
            use_stdout: true,
        };
        let rec3 = execute_single_run(&store, &stdout_adapter, &test_req(RunMode::Check, 2)).unwrap();
        assert_eq!(rec3.status, RunStatus::HarnessError);
        assert_eq!(rec3.event_count, 0);
        assert_eq!(rec3.steps, 0);
        assert_eq!(rec3.event_hash, compute_event_hash(b""));
        let msg3 = rec3.failure.as_ref().expect("failure info").message.as_str();
        assert!(msg3.contains("ImportError"), "unexpected msg3: {msg3}");
    }

    /// Writes what a real worker's abort finalizer writes (the flushed `events.jsonl`, then
    /// `.worker_result.json` with the given status), then hangs past the wall timeout.
    struct ResultThenHangAdapter {
        status: &'static str,
    }

    impl WorkerAdapter for ResultThenHangAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let failure = if self.status == "pass" {
                "null"
            } else {
                r#"{"kind":"step_budget_exhausted","message":"max_steps exceeded (5000)","step":5001,"thread":"T1","location":null,"deadlock":null,"divergence":null}"#
            };
            let script = format!(
                r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
: > "$run_dir/events.jsonl"
cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"{status}","exitCode":1,"steps":5001,"virtualTimeNs":0,"failure":{failure}}}
EOF
exec sleep 30
"#,
                status = self.status,
            );
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn wall_timeout_prefers_failure_result_written_before_timeout() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut req = test_req(RunMode::Check, 0);
        req.wall_timeout_ms = 1500;

        let rec = execute_single_run(&store, &ResultThenHangAdapter { status: "timeout" }, &req).unwrap();
        assert_eq!(rec.status, RunStatus::Timeout);
        let failure = rec.failure.as_ref().expect("failure info");
        assert_eq!(failure.kind, "step_budget_exhausted", "original abort kind kept: {failure:?}");
        assert_eq!(failure.message, "max_steps exceeded (5000)");

        // A pass followed by a hang is still a wall timeout.
        let rec2 = execute_single_run(&store, &ResultThenHangAdapter { status: "pass" }, &test_req_with_wall(1)).unwrap();
        assert_eq!(rec2.status, RunStatus::Timeout);
        assert_eq!(rec2.failure.as_ref().expect("failure info").kind, "wall_timeout");
    }

    fn test_req_with_wall(seed: u64) -> RunRequest {
        let mut req = test_req(RunMode::Check, seed);
        req.wall_timeout_ms = 1500;
        req
    }

    /// Prints JVM CDS noise plus `last_line` on stderr, sleeps, then exits with `code`, writing no result.
    struct ExitWithoutResultAdapter {
        sleep: &'static str,
        code: i32,
        last_line: &'static str,
    }

    impl WorkerAdapter for ExitWithoutResultAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let script = format!(
                "echo 'Java HotSpot(TM) 64-Bit Server VM warning: Sharing is only supported for boot loader \
                 classes because bootstrap classpath has been appended' >&2\n\
                 echo '{last}' >&2\n\
                 echo 'Picked up JAVA_TOOL_OPTIONS: -Xmx1g' >&2\n\
                 sleep {sleep}\n\
                 exit {code}\n",
                last = self.last_line,
                sleep = self.sleep,
                code = self.code,
            );
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn wall_timeout_watchdog_exit_137_without_result_is_wall_timeout() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut req = test_req(RunMode::Check, 0);
        req.wall_timeout_ms = 2_000;
        req.no_cache = true;
        // Exits 137 at ~the limit (the in-JVM watchdog: >= 95% of it), inside the CLI's kill grace
        // (2000 + 250 ms). Real time is unavoidable here: the classification is about elapsed wall time.
        let adapter = ExitWithoutResultAdapter { sleep: "1.95", code: 137, last_line: "still discovering" };
        let rec = execute_single_run(&store, &adapter, &req).unwrap();
        assert_eq!(rec.status, RunStatus::Timeout, "{:?}", rec.failure);
        let failure = rec.failure.as_ref().expect("failure info");
        assert_eq!(failure.kind, "wall_timeout");
        assert_eq!(
            failure.message,
            "worker exceeded wall-clock timeout of 2000ms (killed by the in-process watchdog); \
             raise --wall-timeout or see stderr.log"
        );
        assert_eq!(classify_outcome(&rec), OutcomeClass::EnvironmentFailure);
    }

    #[test]
    fn wall_timeout_not_claimed_for_early_exit_137_and_jvm_noise_is_skipped() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut req = test_req(RunMode::Check, 0);
        req.wall_timeout_ms = 30_000;
        req.no_cache = true;
        let adapter = ExitWithoutResultAdapter { sleep: "0", code: 137, last_line: "boom: real error" };
        let rec = execute_single_run(&store, &adapter, &req).unwrap();
        let failure = rec.failure.as_ref().expect("failure info");
        assert_ne!(failure.kind, "wall_timeout", "{failure:?}");
        assert!(failure.message.contains("boom: real error"), "{}", failure.message);
        assert!(!failure.message.contains("Sharing is only supported"), "{}", failure.message);
        assert!(!failure.message.contains("Picked up JAVA_TOOL_OPTIONS"), "{}", failure.message);
    }

    #[test]
    fn wall_timeout_watchdog_classification_and_grace() {
        assert!(is_watchdog_wall_timeout_exit(Some(137), 120_000, 120_000));
        assert!(is_watchdog_wall_timeout_exit(Some(137), 114_000, 120_000), "95% of the limit");
        assert!(is_watchdog_wall_timeout_exit(None, 121_000, 120_000), "signal kill");
        assert!(!is_watchdog_wall_timeout_exit(Some(137), 113_000, 120_000), "early 137 is not a timeout");
        assert!(!is_watchdog_wall_timeout_exit(Some(1), 125_000, 120_000), "ordinary exit code");
        assert!(!is_watchdog_wall_timeout_exit(Some(137), 125_000, 0));
        assert_eq!(watchdog_kill_grace_ms(150), 250);
        assert_eq!(watchdog_kill_grace_ms(45_000), 2_250);
        assert_eq!(watchdog_kill_grace_ms(120_000), 5_000);
        // The agent's flush budget (limit/25 in 200..=2000 ms) always fits inside the grace.
        for limit in [100u64, 1_000, 5_000, 45_000, 120_000, 3_600_000] {
            let agent_budget = (limit / 25).clamp(200, 2_000);
            assert!(agent_budget < watchdog_kill_grace_ms(limit), "limit {limit}");
        }
    }

    #[test]
    fn wall_timeout_log_tail_skips_jvm_noise_lines() {
        let dir = tempdir().unwrap();
        let p = dir.path().join("stderr.log");
        fs::write(
            &p,
            "OpenJDK 64-Bit Server VM warning: Sharing is only supported for boot loader classes because \
             bootstrap classpath has been appended\nWARNING: A Java agent has been loaded dynamically (x)\n",
        )
        .unwrap();
        assert_eq!(read_log_tail(&p), "", "all-noise tail is empty");
        fs::write(&p, "Picked up JAVA_TOOL_OPTIONS: -Xss1m\nreal: failure\n").unwrap();
        assert_eq!(read_log_tail(&p), "real: failure");
    }

    #[test]
    fn scrubbed_env_for_seed_is_deterministic_and_varies_by_seed() {
        let a1 = scrubbed_env_for_seed(42);
        let a2 = scrubbed_env_for_seed(42);
        assert_eq!(a1, a2);
        assert!(!a1.0.is_empty() && !a1.1.is_empty() && !a1.2.is_empty());

        let distinct: std::collections::HashSet<_> =
            (0..20).map(scrubbed_env_for_seed).collect();
        assert!(
            distinct.len() > 1,
            "expected scrubbed_env_for_seed to vary across seeds"
        );
    }

    #[test]
    fn scrub_env_strips_parent_vars_preserves_essentials_and_writes_worker_config() {
        use crate::schema::ClockEpoch;

        let _no_cache_guard = lock_clear_no_cache();

        struct EnvRestore(Vec<(String, Option<std::ffi::OsString>)>);
        impl EnvRestore {
            fn set(vars: &[(&str, &str)]) -> Self {
                let mut prev = Vec::with_capacity(vars.len());
                for (k, v) in vars {
                    prev.push(((*k).to_string(), std::env::var_os(k)));
                    std::env::set_var(k, v);
                }
                Self(prev)
            }
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                for (k, old) in self.0.drain(..).rev() {
                    match old {
                        Some(val) => std::env::set_var(&k, val),
                        None => std::env::remove_var(&k),
                    }
                }
            }
        }

        struct EnvInspectAdapter;
        impl WorkerAdapter for EnvInspectAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cp "$cfg" "$run_dir/captured_config.json"
cat > "$run_dir/captured_env.txt" <<EOF
HOME=${HOME:-__UNSET__}
CANARY=${REWIND_TEST_CANARY:-__UNSET__}
PATH_SET=${PATH:+yes}
JAVA_HOME=${JAVA_HOME:-__UNSET__}
VIRTUAL_ENV=${VIRTUAL_ENV:-__UNSET__}
REWIND_CONFIG=${REWIND_CONFIG:-__UNSET__}
USER=${USER:-__UNSET__}
TZ=${TZ:-__UNSET__}
LANG=${LANG:-__UNSET__}
LC_ALL=${LC_ALL:-__UNSET__}
EOF
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"failure":null}
EOF
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: vec![
                        ("TZ".to_string(), "UTC".to_string()),
                        ("LC_ALL".to_string(), "C".to_string()),
                    ],
                    cwd: None,
                })
            }
        }

        let _guard = EnvRestore::set(&[
            ("HOME", "/tmp/fake_home_for_scrub_test"),
            ("REWIND_TEST_CANARY", "secret_leak"),
            ("JAVA_HOME", "/tmp/fake_java_home"),
            ("VIRTUAL_ENV", "/tmp/fake_venv"),
        ]);

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut req = test_req(RunMode::Check, 13);
        req.perturbations = PerturbationConfig {
            clock_chaos: true,
            clock_epoch: Some(ClockEpoch::Y2038),
            listdir_shuffle: true,
            hermetic_fs: true,
            fail_on_unhermetic_fs: true,
            scrub_env: true,
            gc_chaos: true,
            test_order_seed: Some(42),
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
            ..PerturbationConfig::default()
        };

        let rec = execute_single_run(&store, &EnvInspectAdapter, &req).unwrap();
        assert_eq!(rec.status, RunStatus::Pass);
        assert_eq!(
            rec.perturbations,
            PerturbationConfig {
                preempt_on: Some(req.preempt_on.clone()),
                target_kind: Some(req.target_kind.clone()),
                ..req.perturbations.clone()
            }
        );

        let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
        let env_txt = fs::read_to_string(run_dir.join("captured_env.txt")).unwrap();
        let (expected_user, expected_tz, expected_lang) = scrubbed_env_for_seed(13);

        assert!(env_txt.contains("HOME=__UNSET__"), "env:\n{env_txt}");
        assert!(env_txt.contains("CANARY=__UNSET__"), "env:\n{env_txt}");
        assert!(env_txt.contains("PATH_SET=yes"), "env:\n{env_txt}");
        assert!(
            env_txt.contains("JAVA_HOME=/tmp/fake_java_home"),
            "env:\n{env_txt}"
        );
        assert!(
            env_txt.contains("VIRTUAL_ENV=/tmp/fake_venv"),
            "env:\n{env_txt}"
        );
        assert!(
            !env_txt.contains("REWIND_CONFIG=__UNSET__"),
            "env:\n{env_txt}"
        );
        assert!(
            env_txt.contains(&format!("USER={expected_user}")),
            "env:\n{env_txt}"
        );
        assert!(
            env_txt.contains(&format!("TZ={expected_tz}")),
            "env:\n{env_txt}"
        );
        assert!(
            env_txt.contains(&format!("LANG={expected_lang}")),
            "env:\n{env_txt}"
        );
        assert!(env_txt.contains("LC_ALL=__UNSET__"), "env:\n{env_txt}");

        let cfg: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cfg["clockChaos"], true);
        assert_eq!(cfg["clockEpoch"], "y2038");
        assert_eq!(cfg["clockEpochPreset"], "y2038");
        assert_eq!(cfg["listdirShuffle"], true);
        assert_eq!(cfg["hermeticFs"], true);
        assert_eq!(cfg["failOnUnhermeticFs"], true);
        assert_eq!(cfg["scrubEnv"], true);
        assert_eq!(cfg["gcChaos"], true);
        assert_eq!(cfg["testOrderSeed"], 42);
        assert_eq!(cfg["checkStateLeak"], true);
        assert_eq!(cfg["detectSubprocess"], true);
        assert_eq!(cfg["detectLockCycles"], true);
        assert_eq!(cfg["detectRaces"], true);
        assert_eq!(cfg["checkResourceLeaks"], true);
        assert_eq!(cfg["cancelChaos"], true);
        assert_eq!(cfg["seedEntropy"], true);
        assert_eq!(cfg["spuriousWakeups"], true);
        assert_eq!(cfg["staleReads"], true);
        assert_eq!(cfg["timeoutChaos"], true);
        assert_eq!(cfg["interruptChaos"], true);
    }

    struct CalibrationInspectAdapter {
        observed_steps: u64,
    }

    impl WorkerAdapter for CalibrationInspectAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let steps = self.observed_steps;
            let script = format!(
                r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cp "$cfg" "$run_dir/captured_config.json"
cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"shared.py:10","res":"shared_x","detail":""}}
{{"step":2,"t":0,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"shared.py:10","res":"shared_x","detail":""}}
{{"step":3,"t":0,"tid":"T0","kind":"SYNC_ACQUIRE","op":"lock","loc":"lock.py:20","res":"L1","detail":""}}
{{"step":4,"t":0,"tid":"T1","kind":"SYNC_BLOCK","op":"lock","loc":"lock.py:21","res":"L1","detail":""}}
{{"step":5,"t":0,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"local.py:30","res":"only_t0","detail":""}}
{{"step":6,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"step_only.py:40","res":"step_res","detail":""}}
{{"step":7,"t":0,"tid":"T1","kind":"STEP","op":"line","loc":"step_only.py:40","res":"step_res","detail":""}}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":{steps},"virtualTimeNs":0,"failure":null,"targetReached":true}}
EOF
"#
            );
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn check_batch_auto_calibrates_pct_horizon_for_pct_and_pct_sync_only_when_multi_seed() {
        for (strategy, observed_steps, expected_horizon) in [
            (StrategyKind::Pct, 25, 25),
            (StrategyKind::PctSync, 3, 8),
        ] {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let adapter = CalibrationInspectAdapter { observed_steps };
            let mut req = test_req(RunMode::Check, 0);
            req.strategy = strategy;

            let batch = execute_check_batch(&store, &adapter, &req, 3, Some(2), 3).unwrap();
            assert_eq!(batch.records.len(), 3);

            for rec in &batch.records {
                let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
                let cfg: serde_json::Value = serde_json::from_str(
                    &fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
                )
                .unwrap();
                if rec.seed == 0 {
                    assert!(cfg.get("pctHorizon").is_none(), "seed 0 should not have calibrated pctHorizon");
                } else {
                    assert_eq!(
                        cfg["pctHorizon"], expected_horizon,
                        "strategy {strategy} seed {} pctHorizon mismatch",
                        rec.seed
                    );
                }
            }
        }

        // Single-seed PCT must not calibrate pctHorizon.
        {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let adapter = CalibrationInspectAdapter { observed_steps: 25 };
            let mut req = test_req(RunMode::Check, 0);
            req.strategy = StrategyKind::Pct;
            let batch = execute_check_batch(&store, &adapter, &req, 1, Some(1), 1).unwrap();
            let (_, run_dir) = store.resolve_run(&batch.records[0].run_id).unwrap();
            let cfg: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
            )
            .unwrap();
            assert!(cfg.get("pctHorizon").is_none());
        }

        // StrategyKind::Random must not calibrate pctHorizon even with multiple seeds.
        {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let adapter = CalibrationInspectAdapter { observed_steps: 25 };
            let mut req = test_req(RunMode::Check, 0);
            req.strategy = StrategyKind::Random;
            let batch = execute_check_batch(&store, &adapter, &req, 3, Some(2), 3).unwrap();
            for rec in &batch.records {
                let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
                let cfg: serde_json::Value = serde_json::from_str(
                    &fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
                )
                .unwrap();
                assert!(cfg.get("pctHorizon").is_none());
            }
        }
    }

    #[test]
    fn conflict_strategy_extracts_multi_thread_conflict_sites_and_passes_with_pct_horizon() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = CalibrationInspectAdapter { observed_steps: 19 };
        let mut req = test_req(RunMode::Check, 0);
        req.strategy = StrategyKind::Conflict;

        let batch = execute_check_batch(&store, &adapter, &req, 3, Some(2), 3).unwrap();
        assert_eq!(batch.records.len(), 3);

        let expected_sites = serde_json::json!(["L1", "shared.py:10", "shared_x"]);
        for rec in &batch.records {
            let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
            let cfg: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
            )
            .unwrap();
            if rec.seed == 0 {
                assert!(cfg.get("pctHorizon").is_none());
                assert!(cfg.get("conflictSites").is_none());
            } else {
                assert_eq!(cfg["pctHorizon"], 19);
                assert_eq!(cfg["conflictSites"], expected_sites);
            }
        }
    }

    #[test]
    fn check_batch_portfolio_cycles_all_five_strategies_and_propagates_calibration() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = CalibrationInspectAdapter { observed_steps: 23 };
        let req = test_req(RunMode::Check, 0);

        let batch = execute_check_batch_portfolio(
            &store,
            &adapter,
            &req,
            6,
            Some(2),
            6,
            Some(DETERMINISTIC_PORTFOLIO),
        )
        .unwrap();
        assert_eq!(batch.records.len(), 6);

        let expected_strategies = [
            StrategyKind::Pct,
            StrategyKind::Wakeup,
            StrategyKind::PctSync,
            StrategyKind::Conflict,
            StrategyKind::Starve,
            StrategyKind::Pct,
        ];
        let expected_sites = serde_json::json!(["L1", "shared.py:10", "shared_x"]);

        for (idx, rec) in batch.records.iter().enumerate() {
            assert_eq!(rec.seed, idx as u64);
            assert_eq!(
                rec.strategy, expected_strategies[idx],
                "seed {} expected strategy {:?}",
                rec.seed, expected_strategies[idx]
            );
            let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
            let cfg: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(cfg["strategy"], expected_strategies[idx].to_string());
            if idx == 0 {
                assert!(cfg.get("pctHorizon").is_none());
                assert!(cfg.get("conflictSites").is_none());
            } else {
                assert_eq!(cfg["pctHorizon"], 23);
                assert_eq!(cfg["conflictSites"], expected_sites);
            }
        }

        // Single-seed portfolio runs seed 0 with Wakeup.
        {
            let dir_single = tempdir().unwrap();
            let store_single = RunStore::new(dir_single.path().join("runs"));
            let batch_single = execute_check_batch_portfolio(
                &store_single,
                &adapter,
                &req,
                1,
                Some(1),
                1,
                Some(DETERMINISTIC_PORTFOLIO),
            )
            .unwrap();
            assert_eq!(batch_single.records.len(), 1);
            assert_eq!(batch_single.records[0].strategy, StrategyKind::Wakeup);
        }

        // portfolio = None delegates to single-strategy execute_check_batch.
        {
            let dir_none = tempdir().unwrap();
            let store_none = RunStore::new(dir_none.path().join("runs"));
            let mut single_req = test_req(RunMode::Check, 0);
            single_req.strategy = StrategyKind::Starve;
            let batch_none =
                execute_check_batch_portfolio(&store_none, &adapter, &single_req, 3, Some(1), 3, None)
                    .unwrap();
            assert_eq!(batch_none.records.len(), 3);
            assert!(batch_none
                .records
                .iter()
                .all(|r| r.strategy == StrategyKind::Starve));
        }
    }

    static ENV_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Test guard that serializes `REWIND_NO_CACHE` mutations across parallel tests
    /// and restores the prior environment value before releasing the mutex.
    pub(crate) struct NoCacheEnvGuard {
        prev_no_cache: Option<std::ffi::OsString>,
        _env_guard: std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for NoCacheEnvGuard {
        fn drop(&mut self) {
            match self.prev_no_cache.take() {
                Some(v) => std::env::set_var("REWIND_NO_CACHE", v),
                None => std::env::remove_var("REWIND_NO_CACHE"),
            }
        }
    }

    pub(crate) fn lock_clear_no_cache() -> NoCacheEnvGuard {
        let env_guard = ENV_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        std::env::remove_var("REWIND_NO_CACHE");
        NoCacheEnvGuard {
            prev_no_cache,
            _env_guard: env_guard,
        }
    }

    #[test]
    fn result_cache_hit_miss_bypass_and_exclusions_in_execute_single_run_detailed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _no_cache_guard = lock_clear_no_cache();

        struct CountingAdapter {
            calls: AtomicUsize,
            mode: &'static str,
        }
        impl WorkerAdapter for CountingAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let script = match self.mode {
                    "clean_pass" => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"app.py:5","res":"x","detail":""}
{"step":2,"t":0,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"app.py:5","res":"x","detail":""}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":123,"failure":null,"targetReached":true}
EOF
"#,
                    "unmanaged_event" => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":0,"tid":"T0","kind":"UNMANAGED","op":"thread","loc":"","res":"","detail":"raw"}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true}
EOF
"#,
                    "external_io_event" => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":0,"tid":"T0","kind":"EXTERNAL_IO","op":"socket","loc":"","res":"","detail":"io"}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true}
EOF
"#,
                    "fail_run" => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"boom","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
"#,
                    _ => unreachable!(),
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = CountingAdapter {
            calls: AtomicUsize::new(0),
            mode: "clean_pass",
        };
        let req = test_req(RunMode::Check, 11);

        // First call: cache miss, runs worker, populates ResultCache
        let first = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!first.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::Relaxed), 1);
        assert_eq!(first.first_concurrent_step, Some(2));
        assert_eq!(first.last_concurrent_step, Some(2));
        assert_eq!(first.conflict_sites, vec!["app.py:5".to_string(), "x".to_string()]);

        // Second call: cache hit, does NOT run worker, preserves concurrent window & conflict_sites
        let second = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(second.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::Relaxed), 1);
        assert_eq!(second.record.status, RunStatus::Pass);
        assert_eq!(second.record.event_hash, first.record.event_hash);
        assert_eq!(second.record.event_count, first.record.event_count);
        assert_eq!(second.record.steps, first.record.steps);
        assert_eq!(second.record.virtual_time_ns, first.record.virtual_time_ns);
        assert_eq!(second.record.duration_ms, 0);
        assert_eq!(second.first_concurrent_step, Some(2));
        assert_eq!(second.last_concurrent_step, Some(2));
        assert_eq!(second.conflict_sites, vec!["app.py:5".to_string(), "x".to_string()]);

        // no_cache = true bypasses cache
        let mut no_cache_req = req.clone();
        no_cache_req.no_cache = true;
        let third = execute_single_run_detailed(&store, &adapter, &no_cache_req).unwrap();
        assert!(!third.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::Relaxed), 2);

        // REWIND_NO_CACHE=1 bypasses cache
        std::env::set_var("REWIND_NO_CACHE", "1");
        let fourth = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!fourth.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::Relaxed), 3);
        std::env::remove_var("REWIND_NO_CACHE");

        // UNMANAGED, EXTERNAL_IO, and Fail must NEVER be cached
        for (mode, seed) in [
            ("unmanaged_event", 101),
            ("external_io_event", 102),
            ("fail_run", 103),
        ] {
            let ex_dir = tempdir().unwrap();
            let ex_store = RunStore::new(ex_dir.path().join("runs"));
            let ex_adapter = CountingAdapter {
                calls: AtomicUsize::new(0),
                mode,
            };
            let ex_req = test_req(RunMode::Check, seed);
            let r1 = execute_single_run_detailed(&ex_store, &ex_adapter, &ex_req).unwrap();
            assert!(!r1.cache_hit);
            let r2 = execute_single_run_detailed(&ex_store, &ex_adapter, &ex_req).unwrap();
            assert!(!r2.cache_hit, "mode {mode} should not be cached");
            assert_eq!(ex_adapter.calls.load(Ordering::Relaxed), 2);
        }
    }

    #[test]
    fn pass_fast_mode_behavior_across_pass_fail_debug_replay_and_fork() {
        struct PassFastMockAdapter {
            omit_events: bool,
            status_fail: bool,
        }
        impl WorkerAdapter for PassFastMockAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let hash = compute_event_hash(b"{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n");
                let omit = if self.omit_events { "1" } else { "0" };
                let fail = if self.status_fail { "1" } else { "0" };
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cp "$cfg" "$run_dir/captured_config.json"
if [ "{omit}" = "0" ]; then
  echo '{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}' > "$run_dir/events.jsonl"
fi
if [ "{fail}" = "1" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":10,"eventCount":1,"eventHash":"{hash}","failure":{{"kind":"assertion","message":"boom","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
else
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":10,"eventCount":1,"eventHash":"{hash}","failure":null}}
EOF
fi
"#
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        // 1. pass_fast=true, Check, !debug, status=pass, omitted events.jsonl => accepted!
        let mut req = test_req(RunMode::Check, 1);
        req.pass_fast = true;
        req.no_cache = true;
        let pass_omit = PassFastMockAdapter {
            omit_events: true,
            status_fail: false,
        };
        let out = execute_single_run_detailed(&store, &pass_omit, &req).unwrap();
        assert_eq!(out.record.status, RunStatus::Pass);
        assert_eq!(out.record.event_count, 1);
        assert!(!out.record.event_hash.is_empty());

        // 2. pass_fast=true, status=fail without events.jsonl => rejected as Error (not accepted as pass_fast)
        let fail_omit = PassFastMockAdapter {
            omit_events: true,
            status_fail: true,
        };
        let fail_out = execute_single_run_detailed(&store, &fail_omit, &req).unwrap();
        assert_eq!(fail_out.record.status, RunStatus::Error);
        assert_eq!(fail_out.record.event_count, 0);
        assert_eq!(fail_out.record.steps, 0);
        assert_eq!(
            fail_out.record.failure.as_ref().map(|f| f.kind.as_str()),
            Some("assertion")
        );

        // Also verify pass_fast=true without events.jsonl and failure=null when status=fail yields missing_events
        struct FailNullWithoutEventsAdapter;
        impl WorkerAdapter for FailNullWithoutEventsAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let hash = compute_event_hash(b"{\"step\":0}\n");
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":10,"eventCount":1,"eventHash":"{hash}","failure":null}}
EOF
"#
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let fail_null_out =
            execute_single_run_detailed(&store, &FailNullWithoutEventsAdapter, &req).unwrap();
        assert_eq!(fail_null_out.record.status, RunStatus::Error);
        assert_eq!(
            fail_null_out.record.failure.as_ref().map(|f| f.kind.as_str()),
            Some("missing_events")
        );

        // 3. debug=true forces effective pass_fast=false and requires events.jsonl
        let mut debug_req = req.clone();
        debug_req.debug = true;
        let debug_out = execute_single_run_detailed(&store, &pass_omit, &debug_req).unwrap();
        assert_eq!(debug_out.record.status, RunStatus::Error);
        let (_, dbg_dir) = store.resolve_run(&debug_out.record.run_id).unwrap();
        let dbg_cfg: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(dbg_dir.join("captured_config.json")).unwrap(),
        )
        .unwrap();
        assert!(dbg_cfg.get("passFast").is_none());

        // 4. Parent run with events.jsonl for Replay & Fork
        let write_events = PassFastMockAdapter {
            omit_events: false,
            status_fail: false,
        };
        let mut parent_req = test_req(RunMode::Check, 2);
        parent_req.no_cache = true;
        let parent = execute_single_run_detailed(&store, &write_events, &parent_req).unwrap();
        assert_eq!(parent.record.status, RunStatus::Pass);
        let (_, parent_dir) = store.resolve_run(&parent.record.run_id).unwrap();

        // Replay with pass_fast=true still forces effective pass_fast=false and rejects omitted events.jsonl
        let mut replay_req = test_req(
            RunMode::Replay {
                parent_run_id: parent.record.run_id.clone(),
                parent_dir: parent_dir.clone(),
            },
            2,
        );
        replay_req.pass_fast = true;
        let replay_out = execute_single_run_detailed(&store, &pass_omit, &replay_req).unwrap();
        assert_eq!(replay_out.record.status, RunStatus::Error);

        // Fork with pass_fast=true still forces effective pass_fast=false and rejects omitted events.jsonl
        let mut fork_req = test_req(
            RunMode::Fork {
                parent_run_id: parent.record.run_id,
                parent_dir,
                from_step: 0,
            },
            3,
        );
        fork_req.pass_fast = true;
        let fork_out = execute_single_run_detailed(&store, &pass_omit, &fork_req).unwrap();
        assert_eq!(fork_out.record.status, RunStatus::Error);
    }

    #[test]
    fn seed_zero_calibration_propagates_concurrent_window_and_pass_fast_including_on_cache_hit() {
        let _no_cache_guard = lock_clear_no_cache();

        for strategy in [
            StrategyKind::Pct,
            StrategyKind::PctSync,
            StrategyKind::Conflict,
            StrategyKind::Guided,
        ] {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let adapter = CalibrationInspectAdapter { observed_steps: 21 };
            let mut req = test_req(RunMode::Check, 0);
            req.strategy = strategy;
            req.no_cache = true;

            let batch = execute_check_batch(&store, &adapter, &req, 3, Some(1), 3).unwrap();
            assert_eq!(batch.records.len(), 3);

            for rec in &batch.records {
                let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
                let cfg: serde_json::Value = serde_json::from_str(
                    &fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
                )
                .unwrap();
                if rec.seed == 0 {
                    assert!(cfg.get("passFast").is_none(), "seed 0 must have pass_fast=false");
                    assert!(cfg.get("firstConcurrentStep").is_none());
                    assert!(cfg.get("lastConcurrentStep").is_none());
                } else {
                    assert_eq!(cfg["passFast"], true);
                    assert_eq!(cfg["pctHorizon"], 21);
                    assert_eq!(cfg["firstConcurrentStep"], 2);
                    assert_eq!(cfg["lastConcurrentStep"], 7);
                    if matches!(strategy, StrategyKind::Conflict | StrategyKind::Guided) {
                        assert_eq!(
                            cfg["conflictSites"],
                            serde_json::json!(["L1", "shared.py:10", "shared_x"])
                        );
                    }
                }
            }
        }

        // Portfolio (`all`) propagates concurrent window and passFast
        {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let adapter = CalibrationInspectAdapter { observed_steps: 17 };
            let mut req = test_req(RunMode::Check, 0);
            req.no_cache = true;

            let batch = execute_check_batch_portfolio(
                &store,
                &adapter,
                &req,
                3,
                Some(1),
                3,
                Some(DETERMINISTIC_PORTFOLIO),
            )
            .unwrap();
            for rec in &batch.records {
                let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
                let cfg: serde_json::Value = serde_json::from_str(
                    &fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
                )
                .unwrap();
                if rec.seed == 0 {
                    assert!(cfg.get("passFast").is_none());
                    assert!(cfg.get("firstConcurrentStep").is_none());
                } else {
                    assert_eq!(cfg["passFast"], true);
                    assert_eq!(cfg["pctHorizon"], 17);
                    assert_eq!(cfg["firstConcurrentStep"], 2);
                    assert_eq!(cfg["lastConcurrentStep"], 7);
                    assert_eq!(
                        cfg["conflictSites"],
                        serde_json::json!(["L1", "shared.py:10", "shared_x"])
                    );
                }
            }
        }

        // ResultCache hit on seed 0 still propagates pctHorizon, conflictSites, firstConcurrentStep, lastConcurrentStep
        {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let adapter = CalibrationInspectAdapter { observed_steps: 29 };

            // Populate seed 0 in ResultCache
            let mut seed0_req = test_req(RunMode::Check, 0);
            seed0_req.strategy = StrategyKind::Conflict;
            let first = execute_single_run_detailed(&store, &adapter, &seed0_req).unwrap();
            assert!(!first.cache_hit);

            // Now run batch of 2 seeds where seed 0 hits ResultCache and seed 1 misses
            let batch = execute_check_batch(&store, &adapter, &seed0_req, 2, Some(1), 2).unwrap();
            assert_eq!(batch.records.len(), 2);

            let seed1_rec = batch.records.iter().find(|r| r.seed == 1).unwrap();
            let (_, seed1_dir) = store.resolve_run(&seed1_rec.run_id).unwrap();
            let cfg: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(seed1_dir.join("captured_config.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(cfg["pctHorizon"], 29);
            assert_eq!(cfg["firstConcurrentStep"], 2);
            assert_eq!(cfg["lastConcurrentStep"], 7);
            assert_eq!(
                cfg["conflictSites"],
                serde_json::json!(["L1", "shared.py:10", "shared_x"])
            );
            assert_eq!(cfg["passFast"], true);
        }
    }

    #[test]
    fn parse_wall_timeout_ms_str_handles_units_and_rejects_zero_or_empty() {
        assert_eq!(parse_wall_timeout_ms_str("5000"), Some(5000));
        assert_eq!(parse_wall_timeout_ms_str("250ms"), Some(250));
        assert_eq!(parse_wall_timeout_ms_str("500ns"), Some(1));
        assert_eq!(parse_wall_timeout_ms_str("500us"), Some(1));
        assert_eq!(parse_wall_timeout_ms_str("2500us"), Some(2));
        assert_eq!(parse_wall_timeout_ms_str("2s"), Some(2000));
        assert_eq!(parse_wall_timeout_ms_str("1m"), Some(60_000));
        assert_eq!(parse_wall_timeout_ms_str("1h"), Some(3_600_000));
        assert_eq!(parse_wall_timeout_ms_str("0"), None);
        assert_eq!(parse_wall_timeout_ms_str("0ms"), None);
        assert_eq!(parse_wall_timeout_ms_str(""), None);
        assert_eq!(parse_wall_timeout_ms_str("  "), None);
        assert_eq!(parse_wall_timeout_ms_str("abc"), None);
        assert_eq!(parse_wall_timeout_ms_str("10d"), None);
    }

    #[test]
    fn child_kill_guard_kills_and_reaps_on_drop_and_panic() {
        let child = Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ChildKillGuard::from_child(child);
            panic!("simulated panic while child is running");
        }));
        assert!(panicked.is_err());

        // `kill -0` returns non-zero only after the process is both dead and reaped.
        let probe = Command::new("/bin/sh")
            .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
            .status()
            .unwrap();
        assert!(
            !probe.success(),
            "expected child PID {pid} to be killed and reaped on panic unwind"
        );
    }

    #[test]
    fn worker_receives_parent_pid_wall_timeout_and_open_piped_stdin() {
        // 1. Direct ChildKillGuard test: piped stdin stays open until close_stdin() triggers EOF.
        {
            let child = Command::new("/bin/sh")
                .args(["-c", "cat >/dev/null"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut guard = ChildKillGuard::from_child(child);
            assert!(guard.stdin_mut().is_some());
            std::thread::sleep(std::time::Duration::from_millis(30));
            assert!(
                guard.try_wait().unwrap().is_none(),
                "expected `cat` to stay blocked while piped stdin is open"
            );
            guard.close_stdin();
            let outcome = guard
                .wait_with_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            match outcome {
                WaitOutcome::Exited(status) => assert!(status.success()),
                WaitOutcome::TimedOut => panic!("expected `cat` to exit promptly after close_stdin"),
            }
        }

        // 2. execute_single_run_detailed delivers REWIND_PARENT_PID, REWIND_WALL_TIMEOUT_MS, and open piped stdin.
        struct StdinAndEnvInspectAdapter;
        impl WorkerAdapter for StdinAndEnvInspectAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/captured_watchdog_env.txt" <<EOF
PARENT_PID=${REWIND_PARENT_PID:-__UNSET__}
WALL_TIMEOUT_MS=${REWIND_WALL_TIMEOUT_MS:-__UNSET__}
EOF
if python3 -c "import select, sys; r, _, _ = select.select([sys.stdin], [], [], 0.05); sys.exit(0 if not r else 1)" 2>/dev/null; then
  echo "STDIN_OPEN=yes" >> "$run_dir/captured_watchdog_env.txt"
else
  # Fallback check when python3 is absent: verify fd 0 is a FIFO/pipe via test -p /dev/fd/0
  if [ -p /dev/fd/0 ]; then
    echo "STDIN_OPEN=yes" >> "$run_dir/captured_watchdog_env.txt"
  else
    echo "STDIN_OPEN=no" >> "$run_dir/captured_watchdog_env.txt"
  fi
fi
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut req = test_req(RunMode::Check, 0);
        req.wall_timeout_ms = 4321;
        req.no_cache = true;
        let rec = execute_single_run(&store, &StdinAndEnvInspectAdapter, &req).unwrap();
        assert_eq!(rec.status, RunStatus::Pass);

        let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
        let captured = fs::read_to_string(run_dir.join("captured_watchdog_env.txt")).unwrap();
        assert!(
            captured.contains(&format!("PARENT_PID={}", std::process::id())),
            "captured:\n{captured}"
        );
        assert!(
            captured.contains("WALL_TIMEOUT_MS=4321"),
            "captured:\n{captured}"
        );
        assert!(captured.contains("STDIN_OPEN=yes"), "captured:\n{captured}");
    }

    #[test]
    fn wall_timeout_kills_hung_worker_and_reports_timeout() {
        struct HungWorkerAdapter {
            write_partial_events: bool,
        }
        impl WorkerAdapter for HungWorkerAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let partial = if self.write_partial_events { "1" } else { "0" };
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
if [ "{partial}" = "1" ]; then
  printf '{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"partial"}}' > "$run_dir/events.jsonl"
fi
sleep 30
"#
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        for write_partial_events in [false, true] {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let mut req = test_req(RunMode::Check, 0);
            req.wall_timeout_ms = 150;
            req.no_cache = true;
            req.perturbations.step_cost_ns = Some(1_000_000);

            let start = Instant::now();
            let rec = execute_single_run(
                &store,
                &HungWorkerAdapter {
                    write_partial_events,
                },
                &req,
            )
            .unwrap();
            let elapsed = start.elapsed();

            assert!(
                elapsed < std::time::Duration::from_secs(5),
                "wall timeout took too long: {elapsed:?}"
            );
            assert_eq!(rec.status, RunStatus::Timeout);
            assert_eq!(rec.exit_code, 124);
            assert_eq!(
                rec.failure.as_ref().map(|f| f.kind.as_str()),
                Some("wall_timeout")
            );
        }
    }

    #[test]
    fn replayable_false_from_unmanaged_event_or_worker_result_is_excluded_from_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _no_cache_guard = lock_clear_no_cache();

        struct NonReplayableAdapter {
            calls: AtomicUsize,
            mode: &'static str,
        }
        impl WorkerAdapter for NonReplayableAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let script = match self.mode {
                    "worker_replayable_false" => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"replayable":false,"failure":null}
EOF
"#,
                    "had_unmanaged" => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"hadUnmanaged":true,"failure":null}
EOF
"#,
                    "unmanaged_event" => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":0,"tid":"T0","kind":"UNMANAGED","op":"thread","loc":"","res":"","detail":"raw"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
"#,
                    _ => unreachable!(),
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        for (mode, seed) in [
            ("worker_replayable_false", 1),
            ("had_unmanaged", 2),
            ("unmanaged_event", 3),
        ] {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let adapter = NonReplayableAdapter {
                calls: AtomicUsize::new(0),
                mode,
            };
            let req = test_req(RunMode::Check, seed);
            let out1 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
            assert!(!out1.cache_hit);
            assert_eq!(out1.record.replayable, Some(false), "mode={mode}");
            assert!(!out1.record.is_replayable(), "mode={mode}");

            let out2 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
            assert!(!out2.cache_hit, "mode={mode} must not populate ResultCache");
            assert_eq!(adapter.calls.load(Ordering::Relaxed), 2);
        }
    }

    #[test]
    fn step_cost_ns_keeps_failure_kind_and_tags_suspected_step_cost() {
        struct FixedFailureAdapter {
            status: &'static str,
            kind: &'static str,
            message: &'static str,
            omit_failure: bool,
        }
        impl WorkerAdapter for FixedFailureAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let failure_json = if self.omit_failure {
                    "null".to_string()
                } else {
                    format!(
                        r#"{{"kind":"{}","message":"{}","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}"#,
                        self.kind, self.message
                    )
                };
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"{}","exitCode":1,"steps":1,"virtualTimeNs":1000,"failure":{}}}
EOF
"#,
                    self.status, failure_json
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut with_cost = test_req(RunMode::Check, 1);
        with_cost.no_cache = true;
        with_cost.perturbations.step_cost_ns = Some(1_000_000);

        let step_cost_tag =
            |r: &RunRecord| (r.perturbation_induced, r.perturbation_kind.clone());
        let suspected = (Some(true), Some("step_cost".to_string()));

        // assertion under step_cost_ns -> original kind kept, suspicion tagged
        let assertion_rec = execute_single_run(
            &store,
            &FixedFailureAdapter {
                status: "fail",
                kind: "assertion",
                message: "expected 1 got 2",
                omit_failure: false,
            },
            &with_cost,
        )
        .unwrap();
        assert_eq!(
            assertion_rec.failure.as_ref().map(|f| f.kind.as_str()),
            Some("assertion")
        );
        assert_eq!(step_cost_tag(&assertion_rec), suspected);

        // step-budget exhaustion under step_cost_ns is never a timing margin (typed and legacy)
        for (kind, message) in [
            ("step_budget_exhausted", "max_steps exceeded (100)"),
            ("timeout", "max_steps exceeded (100)"),
        ] {
            let budget_rec = execute_single_run(
                &store,
                &FixedFailureAdapter {
                    status: "timeout",
                    kind,
                    message,
                    omit_failure: false,
                },
                &with_cost,
            )
            .unwrap();
            assert_eq!(budget_rec.failure.as_ref().map(|f| f.kind.as_str()), Some(kind));
            assert_eq!(budget_rec.perturbation_induced, None, "{kind}");
            assert_eq!(
                classify_outcome(&budget_rec),
                OutcomeClass::StepBudgetExhausted,
                "{kind}"
            );
        }

        // virtual timeout under step_cost_ns -> original kind kept, suspicion tagged
        let timeout_rec = execute_single_run(
            &store,
            &FixedFailureAdapter {
                status: "timeout",
                kind: "timeout",
                message: "virtual timeout",
                omit_failure: false,
            },
            &with_cost,
        )
        .unwrap();
        assert_eq!(
            timeout_rec.failure.as_ref().map(|f| f.kind.as_str()),
            Some("timeout")
        );
        assert_eq!(step_cost_tag(&timeout_rec), suspected);

        // virtual timeout with failure: null under step_cost_ns -> no synthesized kind, tagged
        let timeout_null_rec = execute_single_run(
            &store,
            &FixedFailureAdapter {
                status: "timeout",
                kind: "",
                message: "",
                omit_failure: true,
            },
            &with_cost,
        )
        .unwrap();
        assert_eq!(timeout_null_rec.failure.as_ref().map(|f| f.kind.as_str()), None);
        assert_eq!(step_cost_tag(&timeout_null_rec), suspected);

        // exception mentioning TimeoutException under step_cost_ns -> kind kept, tagged
        let exc_rec = execute_single_run(
            &store,
            &FixedFailureAdapter {
                status: "fail",
                kind: "exception",
                message: "java.util.concurrent.TimeoutException: timed out",
                omit_failure: false,
            },
            &with_cost,
        )
        .unwrap();
        assert_eq!(
            exc_rec.failure.as_ref().map(|f| f.kind.as_str()),
            Some("exception")
        );
        assert_eq!(step_cost_tag(&exc_rec), suspected);

        // deadlock under step_cost_ns -> not tagged
        let deadlock_rec = execute_single_run(
            &store,
            &FixedFailureAdapter {
                status: "deadlock",
                kind: "deadlock",
                message: "lock cycle",
                omit_failure: false,
            },
            &with_cost,
        )
        .unwrap();
        assert_eq!(
            deadlock_rec.failure.as_ref().map(|f| f.kind.as_str()),
            Some("deadlock")
        );
        assert_eq!(deadlock_rec.perturbation_induced, None);

        // assertion when step_cost_ns is None -> stays assertion
        let mut without_cost = test_req(RunMode::Check, 2);
        without_cost.no_cache = true;
        let plain_rec = execute_single_run(
            &store,
            &FixedFailureAdapter {
                status: "fail",
                kind: "assertion",
                message: "expected 1 got 2",
                omit_failure: false,
            },
            &without_cost,
        )
        .unwrap();
        assert_eq!(
            plain_rec.failure.as_ref().map(|f| f.kind.as_str()),
            Some("assertion")
        );
        assert_eq!(plain_rec.perturbation_induced, None);
    }

    #[test]
    fn forced_worker_config_serializes_and_bypasses_result_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _no_cache_guard = lock_clear_no_cache();

        struct CountingPassAdapter {
            calls: AtomicUsize,
        }
        impl WorkerAdapter for CountingPassAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cp "$cfg" "$run_dir/captured_cfg.json"
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true}
EOF
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = CountingPassAdapter {
            calls: AtomicUsize::new(0),
        };

        // Warm up the cache with an ordinary Check run.
        let base_req = test_req(RunMode::Check, 0);
        let first = execute_single_run_detailed(&store, &adapter, &base_req).unwrap();
        assert!(!first.cache_hit);
        let second = execute_single_run_detailed(&store, &adapter, &base_req).unwrap();
        assert!(second.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::Relaxed), 1);

        // Forced step / forced tid / record_branch_points each bypass ResultCache,
        // get distinct base run IDs, and forward fields into WorkerConfig JSON.
        let mut forced_req = base_req.clone();
        forced_req.forced_step = Some(14);
        forced_req.forced_tid = Some(1);
        forced_req.record_branch_points = true;

        assert_ne!(
            base_run_id_for_req(&base_req),
            base_run_id_for_req(&forced_req)
        );
        let (cache_info, cached_outcome) = check_result_cache(&store, &forced_req, "").unwrap();
        assert!(cache_info.is_none());
        assert!(cached_outcome.is_none());

        let out = execute_single_run_detailed(&store, &adapter, &forced_req).unwrap();
        assert!(!out.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::Relaxed), 2);

        let (_, out_dir) = store.resolve_run(&out.record.run_id).unwrap();
        let cfg_text = fs::read_to_string(out_dir.join("captured_cfg.json")).unwrap();
        let cfg_val: serde_json::Value = serde_json::from_str(&cfg_text).unwrap();
        assert_eq!(cfg_val["forcedStep"], 14);
        assert_eq!(cfg_val["forcedTid"], 1);
        assert_eq!(cfg_val["recordBranchPoints"], true);

        // Also verify individual flags alone bypass ResultCache.
        for mutate in [
            Box::new(|r: &mut RunRequest| r.forced_step = Some(5)) as Box<dyn FnOnce(&mut RunRequest)>,
            Box::new(|r: &mut RunRequest| r.forced_tid = Some(2)),
            Box::new(|r: &mut RunRequest| r.record_branch_points = true),
        ] {
            let mut r = base_req.clone();
            mutate(&mut r);
            assert_ne!(base_run_id_for_req(&base_req), base_run_id_for_req(&r));
            let (ci, co) = check_result_cache(&store, &r, "").unwrap();
            assert!(ci.is_none());
            assert!(co.is_none());
        }
    }

    /// Fake worker for cache-policy tests: a clean, fully-evidenced pass with events and schedule.
    struct CachePolicyAdapter {
        calls: std::sync::atomic::AtomicUsize,
        env: Vec<(String, String)>,
        script: String,
    }

    const CACHE_TEST_EVENTS: &str = concat!(
        r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}"#,
        "\n",
        r#"{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"app.py:5","res":"x","detail":""}"#,
        "\n",
    );
    const CACHE_TEST_RESULT: &str = r#"{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}"#;

    /// Shell worker writing `events` (if any), `schedule.bin` (if `schedule`) and `result`.
    fn cache_test_script(events: Option<&str>, schedule: bool, result: &str) -> String {
        let mut s = String::from(
            r#"cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
"#,
        );
        if let Some(ev) = events {
            s.push_str(&format!("cat > \"$run_dir/events.jsonl\" <<'EOF'\n{ev}EOF\n"));
        }
        if schedule {
            s.push_str("printf 'RWSCHED-fake' > \"$run_dir/schedule.bin\"\n");
        }
        s.push_str(&format!(
            "cat > \"$run_dir/.worker_result.json\" <<'EOF'\n{result}\nEOF\n"
        ));
        s
    }

    impl CachePolicyAdapter {
        fn new(env: &[(&str, &str)]) -> Self {
            Self::with_script(
                env,
                cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT),
            )
        }
        fn with_script(env: &[(&str, &str)], script: String) -> Self {
            Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
                env: env
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                script,
            }
        }
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl WorkerAdapter for CachePolicyAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), self.script.clone()],
                env: self.env.clone(),
                cwd: None,
            })
        }

        fn launch_fingerprint(&self, _req: &RunRequest) -> String {
            worker_command_fingerprint(
                &WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: Vec::new(),
                    env: self.env.clone(),
                    cwd: None,
                },
                &[],
            )
        }
    }

    #[test]
    fn cache_host_pass_does_not_satisfy_different_execution_policy() {
        let _no_cache_guard = lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = CachePolicyAdapter::new(&[]);

        let host = test_req(RunMode::Check, 0);
        assert!(!execute_single_run_detailed(&store, &adapter, &host).unwrap().cache_hit);
        assert!(execute_single_run_detailed(&store, &adapter, &host).unwrap().cache_hit);
        assert_eq!(adapter.calls(), 1);

        // --netns cannot run off Linux, so assert at the lookup that the host pass is not offered.
        let mut netns = host.clone();
        netns.netns = true;
        assert!(check_result_cache(&store, &netns, "").unwrap().1.is_none(), "netns");

        let variants: Vec<(&str, Box<dyn Fn(&mut RunRequest)>)> = vec![
            ("port_isolation", Box::new(|r: &mut RunRequest| r.port_isolation = true)),
            (
                "port_range_base",
                Box::new(|r: &mut RunRequest| r.port_range_base = Some(31_000)),
            ),
            (
                "port_range_size",
                Box::new(|r: &mut RunRequest| r.port_range_size = Some(64)),
            ),
            ("wall_timeout_ms", Box::new(|r: &mut RunRequest| r.wall_timeout_ms = 12_345)),
            ("unmanaged_block_ms", Box::new(|r: &mut RunRequest| r.unmanaged_block_ms = 7)),
            ("pass_fast", Box::new(|r: &mut RunRequest| r.pass_fast = true)),
            (
                "snapshot",
                Box::new(|r: &mut RunRequest| {
                    r.snapshot.mode = crate::snapshot::SnapshotMode::Turbo
                }),
            ),
        ];
        for (label, mutate) in variants {
            let mut r = host.clone();
            mutate(&mut r);
            let before = adapter.calls();
            let out = execute_single_run_detailed(&store, &adapter, &r).unwrap();
            assert!(!out.cache_hit, "{label}: host pass must not satisfy a different policy");
            assert_eq!(adapter.calls(), before + 1, "{label}: worker must be launched");
        }

        // A different launch environment (same inputs_hash) must launch the worker too.
        let env_adapter = CachePolicyAdapter::new(&[("FOO", "1")]);
        let out = execute_single_run_detailed(&store, &env_adapter, &host).unwrap();
        assert!(!out.cache_hit, "env: host pass must not satisfy a different launch env");
        assert_eq!(env_adapter.calls(), 1);
        assert!(execute_single_run_detailed(&store, &env_adapter, &host).unwrap().cache_hit);
        assert_eq!(
            worker_command_fingerprint(
                &WorkerCommand {
                    program: "p".into(),
                    args: vec![],
                    env: vec![("A".into(), "1".into()), ("A".into(), "2".into())],
                    cwd: None,
                },
                &[],
            ),
            worker_command_fingerprint(
                &WorkerCommand {
                    program: "p".into(),
                    args: vec![],
                    env: vec![("A".into(), "2".into())],
                    cwd: None,
                },
                &[],
            ),
            "later env duplicates win"
        );
    }

    #[test]
    fn cache_hit_materializes_verified_owned_artifacts_or_misses() {
        let _no_cache_guard = lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let cache = ResultCache::for_store_dir(store.root());
        let adapter = CachePolicyAdapter::new(&[]);
        let req = test_req(RunMode::Check, 0);

        let src = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!src.cache_hit);
        // Retention deletes passing source runs: a hit must not depend on them.
        store.delete_run(&src.record.run_id).unwrap();

        let hit = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(hit.cache_hit);
        assert_eq!(adapter.calls(), 1);
        assert_eq!(hit.record.replayable, Some(true));
        let (_, hit_dir) = store.resolve_run(&hit.record.run_id).unwrap();
        let events = fs::read(hit_dir.join("events.jsonl")).unwrap();
        assert_eq!(events, CACHE_TEST_EVENTS.as_bytes());
        assert_eq!(compute_event_hash(&events), hit.record.event_hash);
        assert_eq!(fs::read(hit_dir.join("schedule.bin")).unwrap(), b"RWSCHED-fake");

        // A hit owns copies: editing its files does not touch the cache objects.
        fs::write(hit_dir.join("schedule.bin"), b"edited").unwrap();
        let again = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(again.cache_hit);
        let (_, again_dir) = store.resolve_run(&again.record.run_id).unwrap();
        assert_eq!(fs::read(again_dir.join("schedule.bin")).unwrap(), b"RWSCHED-fake");

        // Corrupt or missing objects are a miss: the worker runs again and re-admits.
        let key = check_result_cache(&store, &req, &adapter.launch_fingerprint(&req))
            .unwrap()
            .0
            .unwrap()
            .1;
        let entry = cache.get(&key).unwrap();
        let events_obj = cache.object_path(entry.events_object.as_deref().unwrap());
        fs::write(&events_obj, b"tampered\n").unwrap();
        let before = adapter.calls();
        let miss = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!miss.cache_hit, "corrupt events object must not be served");
        assert_eq!(adapter.calls(), before + 1);
        fs::remove_file(cache.object_path(&entry.schedule_object)).unwrap();
        let miss2 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!miss2.cache_hit, "missing schedule object must not be served");
        assert!(execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
    }

    #[test]
    fn cache_admission_requires_affirmative_evidence() {
        let _no_cache_guard = lock_clear_no_cache();
        let pass_fast_result = r#"{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"eventCount":2,"eventHash":"sha256:0000000000000000000000000000000000000000000000000000000000000000","failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}"#;
        let cases: Vec<(&str, String, bool, bool)> = vec![
            // (label, script, pass_fast, expect_cached)
            (
                "no target receipt",
                cache_test_script(
                    Some(CACHE_TEST_EVENTS),
                    true,
                    r#"{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}"#,
                ),
                false,
                false,
            ),
            (
                "no schedule.bin",
                cache_test_script(Some(CACHE_TEST_EVENTS), false, CACHE_TEST_RESULT),
                false,
                false,
            ),
            (
                "unmanaged threads observed",
                cache_test_script(
                    Some(CACHE_TEST_EVENTS),
                    true,
                    r#"{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true,"unmanagedThreadsObserved":1}"#,
                ),
                false,
                false,
            ),
            (
                "pass-fast without completion receipt",
                cache_test_script(
                    None,
                    true,
                    &pass_fast_result.replace(r#","validCompletion":true"#, ""),
                ),
                true,
                false,
            ),
            (
                "pass-fast with receipts",
                cache_test_script(None, true, pass_fast_result),
                true,
                true,
            ),
            (
                "full evidence",
                cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT),
                false,
                true,
            ),
        ];
        for (label, script, pass_fast, expect_cached) in cases {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let adapter = CachePolicyAdapter::with_script(&[], script);
            let mut req = test_req(RunMode::Check, 1);
            req.pass_fast = pass_fast;
            let first = execute_single_run_detailed(&store, &adapter, &req).unwrap();
            assert_eq!(first.record.status, RunStatus::Pass, "{label}");
            let second = execute_single_run_detailed(&store, &adapter, &req).unwrap();
            assert_eq!(second.cache_hit, expect_cached, "{label}");
            if expect_cached {
                let (_, d) = store.resolve_run(&second.record.run_id).unwrap();
                assert!(d.join("schedule.bin").is_file(), "{label}");
                // A pass-fast hit carries exactly what a cold pass-fast pass leaves: no events.
                assert_eq!(d.join("events.jsonl").is_file(), !pass_fast, "{label}");
            }
        }
    }

    #[test]
    fn forced_fork_prefix_allows_forced_step_switch_while_catching_earlier_divergence() {
        struct ForcedForkAdapter {
            diverge_step_1: bool,
        }
        impl WorkerAdapter for ForcedForkAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let step1_tid = if self.diverge_step_1 { "T1" } else { "T0" };
                let step1_loc = if self.diverge_step_1 {
                    "x.py:77"
                } else {
                    "x.py:1"
                };
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")

if [ "$mode" = "fork" ]; then
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"{step1_tid}","kind":"STEP","op":"line","loc":"{step1_loc}","res":"","detail":""}}
{{"step":2,"t":0,"tid":"T1","kind":"STEP","op":"line","loc":"x.py:2","res":"","detail":""}}
EOF
else
  cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"x.py:1","res":"","detail":""}}
{{"step":2,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"x.py:2","res":"","detail":""}}
EOF
fi

cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":0,"failure":null}}
EOF
"#
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let parent_adapter = ForcedForkAdapter {
            diverge_step_1: false,
        };
        let parent_req = test_req(RunMode::Check, 0);
        let parent = execute_single_run(&store, &parent_adapter, &parent_req).unwrap();
        assert_eq!(parent.status, RunStatus::Pass);

        let (_, parent_dir) = store.resolve_run(&parent.run_id).unwrap();

        // Unforced fork from_step=2 where step 2 switches to T1 -> Divergence at step 2
        let mut unforced_fork = test_req(
            RunMode::Fork {
                parent_run_id: parent.run_id.clone(),
                parent_dir: parent_dir.clone(),
                from_step: 2,
            },
            1,
        );
        unforced_fork.no_cache = true;
        let unforced_rec = execute_single_run(&store, &parent_adapter, &unforced_fork).unwrap();
        assert_eq!(unforced_rec.status, RunStatus::Divergence);
        assert_eq!(
            unforced_rec
                .failure
                .as_ref()
                .and_then(|f| f.divergence.as_ref())
                .map(|d| d.step),
            Some(2)
        );

        // Forced fork from_step=2, forced_step=Some(2), forced_tid=Some(1) where step 1 matches
        // parent and step 2 switches to T1 -> Pass!
        let mut forced_fork = unforced_fork.clone();
        forced_fork.forced_step = Some(2);
        forced_fork.forced_tid = Some(1);
        let forced_rec = execute_single_run(&store, &parent_adapter, &forced_fork).unwrap();
        assert_eq!(forced_rec.status, RunStatus::Pass);

        // Forced fork where step 1 differs from parent -> Divergence at step 1!
        let diverging_adapter = ForcedForkAdapter {
            diverge_step_1: true,
        };
        let diverged_rec = execute_single_run(&store, &diverging_adapter, &forced_fork).unwrap();
        assert_eq!(diverged_rec.status, RunStatus::Divergence);
        assert_eq!(
            diverged_rec
                .failure
                .as_ref()
                .and_then(|f| f.divergence.as_ref())
                .map(|d| d.step),
            Some(1)
        );
    }

    #[test]
    fn worker_env_includes_protocol_version_and_bootstrap_failures_become_harness_error() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let req = test_req(RunMode::Check, 7);

        let env_map = build_worker_env_map(&req, &[]);
        assert_eq!(
            env_map.get("REWIND_CLI_PROTOCOL_VERSION").map(String::as_str),
            Some("1")
        );

        let prepared = prepare_run(&store, &req).unwrap();
        assert_eq!(prepared.worker_config.protocol_version, Some(CLI_PROTOCOL_VERSION));

        assert!(looks_like_harness_bootstrap_failure(
            "Error: Could not find or load main class dev.rewind.agent.RewindAgent"
        ));
        assert!(looks_like_harness_bootstrap_failure(
            "ModuleNotFoundError: No module named 'rewindpy'"
        ));
        assert!(looks_like_harness_bootstrap_failure(
            "protocol version mismatch: expected 1"
        ));
        assert!(!looks_like_harness_bootstrap_failure(
            "AssertionError: expected 2 got 3"
        ));

        // Spawn failure -> HarnessError
        struct MissingBinaryAdapter;
        impl WorkerAdapter for MissingBinaryAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                Ok(WorkerCommand {
                    program: "/nonexistent/rewind-worker-binary-xyz".to_string(),
                    args: Vec::new(),
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let spawn_rec = execute_single_run(&store, &MissingBinaryAdapter, &req).unwrap();
        assert_eq!(spawn_rec.status, RunStatus::HarnessError);
        assert_eq!(
            spawn_rec.failure.as_ref().map(|f| f.kind.as_str()),
            Some("harness_spawn_failed")
        );

        // Error in .worker_result.json with steps == 0 and bootstrap failure message -> promoted to HarnessError
        struct BootstrapErrorAdapter;
        impl WorkerAdapter for BootstrapErrorAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"error","exitCode":1,"steps":0,"virtualTimeNs":0,"failure":{"kind":"bootstrap","message":"No module named 'rewindpy'","step":null,"thread":null,"location":null,"deadlock":null,"divergence":null}}
EOF
exit 1
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let mut req2 = req.clone();
        req2.seed = 8;
        let boot_rec = execute_single_run(&store, &BootstrapErrorAdapter, &req2).unwrap();
        assert_eq!(boot_rec.status, RunStatus::HarnessError);

        // Batch fails fast after seed 0 HarnessError and excludes it from failed_runs
        let batch = execute_check_batch(&store, &MissingBinaryAdapter, &req, 2, Some(1), 0).unwrap();
        assert_eq!(batch.records.len(), 1);
        assert!(batch.failed_runs.is_empty());
    }

    #[test]
    fn unmanaged_threads_observed_propagates_to_run_record() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        struct UnmanagedStatsAdapter;
        impl WorkerAdapter for UnmanagedStatsAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
printf '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}\n' > "$run_dir/events.jsonl"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"unmanagedThreadsObserved":2,"unmanagedThreadNames":["ForkJoinPool-1","timer-thread"],"failure":null}
EOF
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let req = test_req(RunMode::Check, 5);
        let rec = execute_single_run(&store, &UnmanagedStatsAdapter, &req).unwrap();
        assert_eq!(rec.status, RunStatus::Pass);
        assert_eq!(rec.unmanaged_threads_observed, Some(2));
        assert_eq!(
            rec.unmanaged_thread_names,
            Some(vec!["ForkJoinPool-1".to_string(), "timer-thread".to_string()])
        );
    }

    #[test]
    fn find_prior_and_execute_check_batch_with_prior_prepends_without_duplicates() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        struct PriorBatchAdapter;
        impl WorkerAdapter for PriorBatchAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")
strat=$(sed -n 's/.*"strategy": *"\([^"]*\)".*/\1/p' "$cfg")
printf '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}\n' > "$run_dir/events.jsonl"
if [ "$seed" = "77" ] && [ "$strat" = "conflict" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"boom","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
fi
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        // Seed initial prior failure at (77, Conflict)
        let mut prior_req = test_req(RunMode::Check, 77);
        prior_req.strategy = StrategyKind::Conflict;
        let prior_rec = execute_single_run(&store, &PriorBatchAdapter, &prior_req).unwrap();
        assert_eq!(prior_rec.status, RunStatus::Fail);

        // Also seed a HarnessError and a Replay run that must be excluded by find_prior_failing_seed_strategies
        let (_, harness_dir) = store.allocate_run_dir("harness01").unwrap();
        let mut harness_rec = prior_rec.clone();
        harness_rec.run_id = "harness01".to_string();
        harness_rec.seed = 88;
        harness_rec.status = RunStatus::HarnessError;
        store.write_run_record(&harness_dir, &harness_rec).unwrap();

        let (_, replay_dir) = store.allocate_run_dir("replay01").unwrap();
        let mut replay_rec = prior_rec.clone();
        replay_rec.run_id = "replay01".to_string();
        replay_rec.seed = 99;
        replay_rec.strategy = StrategyKind::Replay;
        store.write_run_record(&replay_dir, &replay_rec).unwrap();

        let found = find_prior_failing_seed_strategies(
            &store,
            prior_req.runtime,
            &prior_req.target,
            10,
        )
        .unwrap();
        assert_eq!(found, vec![(77, StrategyKind::Conflict)]);

        // Now run batch of 3 with template seed=0, strategy=Pct, prior=[(77, Conflict), (0, Pct)]
        // (0, Pct) collides with fresh offset=0, so fresh fills with (1, Pct).
        let mut template = test_req(RunMode::Check, 0);
        template.strategy = StrategyKind::Pct;
        let batch = execute_check_batch_with_prior(
            &store,
            &PriorBatchAdapter,
            &template,
            3,
            Some(1),
            3,
            None,
            &[(77, StrategyKind::Conflict), (0, StrategyKind::Pct)],
        )
        .unwrap();

        assert_eq!(batch.records.len(), 3);
        let pairs: Vec<(u64, StrategyKind)> = batch
            .records
            .iter()
            .map(|r| (r.seed, r.strategy))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (0, StrategyKind::Pct),
                (1, StrategyKind::Pct),
                (77, StrategyKind::Conflict),
            ]
        );
        assert_eq!(batch.failed_runs.len(), 1);
        assert_eq!(batch.failed_runs[0].seed, 77);
    }

    #[test]
    fn target_reached_and_target_name_propagate_and_skip_cache_when_false() {
        let _no_cache_guard = lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        struct TargetMetaAdapter;
        impl WorkerAdapter for TargetMetaAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")
printf '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}\n' > "$run_dir/events.jsonl"
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
if [ "$seed" = "1" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"targetReached":false,"targetName":"mod::missing","failure":null}
EOF
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"targetReached":true,"targetName":"mod::ok","failure":null}
EOF
fi
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        // Seed 0: targetReached=true -> propagates to RunRecord, cached, and hit propagates back
        let req0 = test_req(RunMode::Check, 0);
        let out0 = execute_single_run_detailed(&store, &TargetMetaAdapter, &req0).unwrap();
        assert!(!out0.cache_hit);
        assert_eq!(out0.record.target_reached, Some(true));
        assert_eq!(out0.record.target_name.as_deref(), Some("mod::ok"));

        let out0_hit = execute_single_run_detailed(&store, &TargetMetaAdapter, &req0).unwrap();
        assert!(out0_hit.cache_hit);
        assert_eq!(out0_hit.record.target_reached, Some(true));
        assert_eq!(out0_hit.record.target_name.as_deref(), Some("mod::ok"));

        // Seed 1: targetReached=false -> propagates to RunRecord, MUST NOT be cached
        let req1 = test_req(RunMode::Check, 1);
        let out1 = execute_single_run_detailed(&store, &TargetMetaAdapter, &req1).unwrap();
        assert!(!out1.cache_hit);
        assert_eq!(out1.record.target_reached, Some(false));
        assert_eq!(out1.record.target_name.as_deref(), Some("mod::missing"));

        let out1_second = execute_single_run_detailed(&store, &TargetMetaAdapter, &req1).unwrap();
        assert!(!out1_second.cache_hit);
        assert_eq!(out1_second.record.target_reached, Some(false));
    }

    #[test]
    fn finalize_batch_records_and_prior_filter_use_classify_outcome() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let make_rec = |id: &str, seed: u64, status: RunStatus, exit_code: i32, kind: Option<&str>, msg: Option<&str>, target_reached: Option<bool>| {
            let (_, rdir) = store.allocate_run_dir(id).unwrap();
            let failure = kind.map(|k| FailureInfo {
                kind: k.to_string(),
                message: msg.unwrap_or("").to_string(),
                step: Some(1),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            });
            let rec = RunRecord {
                format_version: 1,
                run_id: id.to_string(),
                runtime: RuntimeKind::Python,
                runtime_version: "3.12.0".to_string(),
                target: "x.py::test_fn".to_string(),
                command: vec!["python".to_string()],
                inputs_hash: "sha256:abc".to_string(),
                strategy: StrategyKind::Pct,
                seed,
                depth: 3,
                max_steps: 100,
                timeout_virtual_ns: 1000,
                parent_run_id: None,
                fork_from_step: None,
                status,
                exit_code,
                steps: 1,
                virtual_time_ns: 0,
                event_count: 1,
                event_hash: "sha256:11".to_string(),
                failure,
                started_at_utc: "2026-12-10T00:00:00Z".to_string(),
                duration_ms: 1,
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
                target_reached,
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
            };
            store.write_run_record(&rdir, &rec).unwrap();
            rec
        };

        let r_pass = make_rec("pass0", 0, RunStatus::Pass, 0, None, None, Some(true));
        let r_fail = make_rec("fail1", 1, RunStatus::Fail, 1, Some("assertion"), Some("boom"), Some(true));
        let r_env = make_rec("env2", 2, RunStatus::Timeout, 124, Some("wall_timeout"), Some("timed out"), None);
        let r_unmanaged = make_rec("unm3", 3, RunStatus::UnmanagedError, 1, Some("unmanaged"), Some("thread"), None);
        let r_harness = make_rec("har4", 4, RunStatus::HarnessError, 1, Some("harness_spawn_failed"), Some("missing"), None);
        let r_not_reached = make_rec("nr5", 5, RunStatus::Pass, 0, None, None, Some(false));

        let batch = finalize_batch_records(
            &store,
            vec![
                r_pass.clone(),
                r_fail.clone(),
                r_env.clone(),
                r_unmanaged.clone(),
                r_harness.clone(),
                r_not_reached.clone(),
            ],
            1,
        );

        assert_eq!(batch.retained_passing.len(), 1);
        assert_eq!(batch.retained_passing[0].run_id, "pass0");
        assert_eq!(batch.failed_runs.len(), 1);
        assert_eq!(batch.failed_runs[0].run_id, "fail1");

        let bd = batch.outcome_breakdown();
        assert_eq!(bd.target_pass, 1);
        assert_eq!(bd.target_failure, 1);
        assert_eq!(bd.environment_failure, 1);
        assert_eq!(bd.instrumentation_abort, 1);
        assert_eq!(bd.harness_error, 1);
        assert_eq!(bd.target_not_reached, 1);
        assert_eq!(bd.valid_runs(), 2);

        // Non-valid runs remain on disk for diagnostics
        assert!(store.resolve_run("env2").is_ok());
        assert!(store.resolve_run("unm3").is_ok());
        assert!(store.resolve_run("har4").is_ok());
        assert!(store.resolve_run("nr5").is_ok());

        // find_prior_failing_seed_strategies returns ONLY TargetFailure (seed=1)
        let prior = find_prior_failing_seed_strategies(&store, RuntimeKind::Python, "x.py::test_fn", 10).unwrap();
        assert_eq!(prior, vec![(1, StrategyKind::Pct)]);
    }

    #[test]
    fn port_range_allocator_allocates_disjoint_parallel_blocks_and_validates_bounds() {
        assert!(PortRangeAllocator::new(Some(20_000), Some(0)).is_err());
        assert!(PortRangeAllocator::new(Some(65_500), Some(64)).is_err());
        assert!(compute_port_range_for_attempt(Some(65_500), Some(64), 0).is_err());

        let exact_end = compute_port_range_for_attempt(Some(65_500), Some(36), 0).unwrap();
        assert_eq!(exact_end, PortRange { start: 65_500, end: 65_535 });

        let alloc = PortRangeAllocator::new(Some(20_000), Some(64)).unwrap();
        let l0 = alloc.acquire();
        let l1 = alloc.acquire();
        let l2 = alloc.acquire();
        assert_eq!(l0.range(), PortRange { start: 20_000, end: 20_063 });
        assert_eq!(l1.range(), PortRange { start: 20_064, end: 20_127 });
        assert_eq!(l2.range(), PortRange { start: 20_128, end: 20_191 });
        assert!(l0.range().end < l1.range().start);
        assert!(l1.range().end < l2.range().start);

        let shifted = alloc.acquire_shifted(l0.block_idx());
        assert_ne!(shifted.block_idx(), l0.block_idx());
        assert_ne!(shifted.block_idx(), l1.block_idx());
        assert_ne!(shifted.block_idx(), l2.block_idx());

        drop(l0);
        drop(l1);
        drop(l2);
        drop(shifted);

        // Cursor advances monotonically instead of immediately reusing block 0.
        let l_next = alloc.acquire();
        assert_eq!(l_next.block_idx(), 4);
    }

    #[test]
    fn port_isolation_retries_once_on_bind_collision_and_succeeds_with_shifted_range() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CollideOnceAdapter {
            calls: AtomicUsize,
        }

        impl WorkerAdapter for CollideOnceAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
if [ "$REWIND_PORT_ISOLATION" != "1" ]; then
  echo "missing REWIND_PORT_ISOLATION" >&2
  exit 2
fi
if [ "$REWIND_PORT_RANGE_START" = "21000" ] && [ "$REWIND_PORT_RANGE_END" = "21031" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"bind_collision","message":"Address already in use on port 21000","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
  exit 0
fi
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = CollideOnceAdapter {
            calls: AtomicUsize::new(0),
        };
        let mut req = test_req(RunMode::Check, 0);
        req.port_isolation = true;
        req.port_range_base = Some(21_000);
        req.port_range_size = Some(32);

        let batch = execute_check_batch(&store, &adapter, &req, 1, Some(1), 1).unwrap();
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
        assert_eq!(batch.records.len(), 1);
        assert_eq!(batch.retained_passing.len(), 1);
        assert_eq!(batch.outcome_breakdown().target_pass, 1);
        assert_eq!(batch.outcome_breakdown().environment_failure, 0);
        let listed = store.list_runs(None, None, 20).unwrap();
        assert_eq!(listed.len(), 1);
    }

    #[test]
    fn port_isolation_stops_after_exactly_one_retry_on_persistent_bind_collision() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct AlwaysCollideAdapter {
            calls: AtomicUsize,
        }

        impl WorkerAdapter for AlwaysCollideAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"bind_collision","message":"Address already in use","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
exit 1
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = AlwaysCollideAdapter {
            calls: AtomicUsize::new(0),
        };
        let mut req = test_req(RunMode::Check, 0);
        req.port_isolation = true;
        req.port_range_base = Some(22_000);
        req.port_range_size = Some(16);

        let outcome = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
        assert_eq!(classify_outcome(&outcome.record), OutcomeClass::EnvironmentFailure);
        assert!(is_bind_collision_outcome(&outcome.record));
        let listed = store.list_runs(None, None, 20).unwrap();
        assert_eq!(listed.len(), 1);

        // port_leak is NEVER classified as bind_collision even if message mentions Address already in use
        let mut port_leak_rec = outcome.record.clone();
        port_leak_rec.failure.as_mut().unwrap().kind = "port_leak".to_string();
        assert!(!is_bind_collision_outcome(&port_leak_rec));
    }

    #[test]
    fn validate_netns_support_reports_clear_error_on_non_linux() {
        #[cfg(not(target_os = "linux"))]
        {
            let err = validate_netns_support().unwrap_err().to_string();
            assert!(err.contains("--netns is only supported on Linux"), "err: {err}");
            assert!(err.contains("--port-isolation"), "err: {err}");
        }
    }

    #[test]
    fn snapshot_mode_none_leaves_turbo_prefix_until_step_none() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let parent_dir = dir.path().join("parent");
        fs::create_dir_all(&parent_dir).unwrap();

        let mut req = test_req(
            RunMode::Fork {
                parent_run_id: "parent1".to_string(),
                parent_dir,
                from_step: 100,
            },
            0,
        );
        req.snapshot = crate::snapshot::SnapshotRunConfig {
            mode: crate::snapshot::SnapshotMode::None,
            threshold_steps: Some(10),
            turbo_prefix_until_step: Some(50),
            ..Default::default()
        };

        let prepared = prepare_run(&store, &req).unwrap();
        assert_eq!(prepared.worker_config.turbo_prefix_until_step, None);
        let json = serde_json::to_string(&prepared.worker_config).unwrap();
        assert!(!json.contains("turboPrefixUntilStep"));
    }

    #[test]
    fn snapshot_mode_turbo_forwards_prefix_in_worker_config_and_serializes() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let parent_dir = dir.path().join("parent");
        fs::create_dir_all(&parent_dir).unwrap();

        // Respects from_step when >= threshold_steps and no forced_step.
        let mut req = test_req(
            RunMode::Fork {
                parent_run_id: "parent1".to_string(),
                parent_dir: parent_dir.clone(),
                from_step: 100,
            },
            0,
        );
        req.snapshot = crate::snapshot::SnapshotRunConfig {
            mode: crate::snapshot::SnapshotMode::Turbo,
            threshold_steps: Some(50),
            ..Default::default()
        };
        let prepared = prepare_run(&store, &req).unwrap();
        assert_eq!(prepared.worker_config.turbo_prefix_until_step, Some(100));
        let json = serde_json::to_string(&prepared.worker_config).unwrap();
        assert!(json.contains(r#""turboPrefixUntilStep":100"#), "json: {json}");

        // Respects forced_step: min(from_step, forced_step.saturating_sub(1)).
        req.forced_step = Some(80);
        let prepared_forced = prepare_run(&store, &req).unwrap();
        assert_eq!(
            prepared_forced.worker_config.turbo_prefix_until_step,
            Some(79)
        );

        // Below threshold_steps leaves turbo_prefix_until_step None unless fallback is provided.
        let mut below_req = test_req(
            RunMode::Fork {
                parent_run_id: "parent1".to_string(),
                parent_dir: parent_dir.clone(),
                from_step: 20,
            },
            0,
        );
        below_req.snapshot = crate::snapshot::SnapshotRunConfig {
            mode: crate::snapshot::SnapshotMode::Turbo,
            threshold_steps: Some(50),
            turbo_prefix_until_step: None,
            ..Default::default()
        };
        let prepared_below = prepare_run(&store, &below_req).unwrap();
        assert_eq!(prepared_below.worker_config.turbo_prefix_until_step, None);

        // Fallback to req.snapshot.turbo_prefix_until_step when prepare_worker_config left it None.
        below_req.snapshot.turbo_prefix_until_step = Some(15);
        let prepared_fallback = prepare_run(&store, &below_req).unwrap();
        assert_eq!(
            prepared_fallback.worker_config.turbo_prefix_until_step,
            Some(15)
        );

        // An explicit prefix is checked, not passed through: past the fork step, reaching the
        // forced step, or past the parent schedule length is rejected.
        below_req.snapshot.turbo_prefix_until_step = Some(21);
        let err = prepare_run(&store, &below_req).err().unwrap().to_string();
        assert!(err.contains("past the fork step 20"), "{err}");
        below_req.snapshot.turbo_prefix_until_step = Some(15);
        below_req.forced_step = Some(15);
        let err = prepare_run(&store, &below_req).err().unwrap().to_string();
        assert!(err.contains("reaches the forced step 15"), "{err}");
        below_req.forced_step = None;
        crate::schedule::Schedule::new(0, Vec::new())
            .write_to_file(&parent_dir.join("schedule.bin"))
            .unwrap();
        let err = prepare_run(&store, &below_req).err().unwrap().to_string();
        assert!(err.contains("exceeds the parent schedule length 0"), "{err}");
        fs::remove_file(parent_dir.join("schedule.bin")).unwrap();
        below_req.snapshot.turbo_prefix_until_step = Some(15);

        // End-to-end execute_single_run writes "turboPrefixUntilStep" into .worker_config.json.
        struct InspectConfigAdapter;
        impl WorkerAdapter for InspectConfigAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
grep -q '"turboPrefixUntilStep": 100' "$cfg" || { echo "missing turboPrefixUntilStep in $cfg" >&2; exit 2; }
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let parent_sched = Schedule::new(0, Vec::new());
        parent_sched
            .write_to_file(&parent_dir.join("schedule.bin"))
            .unwrap();
        fs::write(
            parent_dir.join("events.jsonl"),
            "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n",
        )
        .unwrap();

        let mut exec_req = test_req(
            RunMode::Fork {
                parent_run_id: "parent1".to_string(),
                parent_dir,
                from_step: 100,
            },
            0,
        );
        exec_req.snapshot = crate::snapshot::SnapshotRunConfig {
            mode: crate::snapshot::SnapshotMode::Turbo,
            threshold_steps: Some(50),
            ..Default::default()
        };
        let rec = execute_single_run(&store, &InspectConfigAdapter, &exec_req).unwrap();
        assert_eq!(rec.status, RunStatus::Pass);
    }

    #[test]
    fn snapshot_mode_criu_and_vm_validate_backend_availability_cleanly() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct PanicIfSpawnedAdapter {
            called: AtomicBool,
        }
        impl WorkerAdapter for PanicIfSpawnedAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.called.store(true, Ordering::SeqCst);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), "exit 99".to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        // criu and vm are not implemented: both refuse before a run dir is allocated or the
        // adapter builds a command, whatever tools the host has (previously vm ran the worker on
        // the host with REWIND_VM_HYPERVISOR set, and criu on Linux ran it unchanged).
        for (mode, needle) in [
            (crate::snapshot::SnapshotMode::Criu, "--snapshot-mode criu is not implemented"),
            (crate::snapshot::SnapshotMode::Vm, "--snapshot-mode vm is not implemented"),
        ] {
            let mut req = test_req(RunMode::Check, 0);
            req.snapshot = crate::snapshot::SnapshotRunConfig {
                mode,
                ..Default::default()
            };
            let adapter = PanicIfSpawnedAdapter {
                called: AtomicBool::new(false),
            };
            let err = execute_single_run(&store, &adapter, &req).unwrap_err().to_string();
            assert!(err.contains(needle), "{err}");
            assert!(!adapter.called.load(Ordering::SeqCst), "{mode} must not build a command");
            assert!(prepare_run(&store, &req).is_err());
        }
        let allocated = fs::read_dir(dir.path().join("runs"))
            .map(|rd| rd.count())
            .unwrap_or(0);
        assert_eq!(allocated, 0, "refused snapshot modes must not allocate run dirs");
    }

    #[test]
    fn check_batch_fails_fast_on_seed0_harness_error_or_target_not_reached_unless_prior_replayed() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingOutcomeAdapter {
            calls: AtomicUsize,
            seed0_only_target_not_reached: bool,
        }
        impl WorkerAdapter for CountingOutcomeAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let seed0_only = if self.seed0_only_target_not_reached {
                    "True"
                } else {
                    "False"
                };
                let script = format!(
                    r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
seed = int(cfg["seed"])
seed0_only = {seed0_only}
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    out.write(json.dumps({{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""}}) + "\n")
if seed0_only:
    # Seed 0 passes; seed 1+ reports targetReached=false (mixed outcomes must NOT fail fast).
    reached = (seed == 0)
    res = {{"status": "pass", "exitCode": 0, "steps": 1, "virtualTimeNs": 100, "targetReached": reached, "failure": None}}
else:
    res = {{"status": "pass", "exitCode": 0, "steps": 0, "virtualTimeNs": 0, "targetReached": False, "failure": None}}
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#
                );
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script,
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        // 1) execute_check_batch fails fast on seed 0 TargetNotReached.
        let dir1 = tempdir().unwrap();
        let store1 = RunStore::new(dir1.path().join("runs"));
        let adapter1 = CountingOutcomeAdapter {
            calls: AtomicUsize::new(0),
            seed0_only_target_not_reached: false,
        };
        let mut req = test_req(RunMode::Check, 0);
        req.no_cache = true;
        let batch1 = execute_check_batch(&store1, &adapter1, &req, 10, Some(2), 1).unwrap();
        assert_eq!(batch1.records.len(), 1);
        assert_eq!(adapter1.calls.load(Ordering::Relaxed), 1);
        assert_eq!(classify_outcome(&batch1.records[0]), OutcomeClass::TargetNotReached);

        // 2) execute_check_batch_portfolio fails fast on seed 0 TargetNotReached.
        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().join("runs"));
        let adapter2 = CountingOutcomeAdapter {
            calls: AtomicUsize::new(0),
            seed0_only_target_not_reached: false,
        };
        let portfolio = [StrategyKind::Pct, StrategyKind::Wakeup];
        let batch2 = execute_check_batch_portfolio(
            &store2,
            &adapter2,
            &req,
            10,
            Some(2),
            1,
            Some(&portfolio),
        )
        .unwrap();
        assert_eq!(batch2.records.len(), 1);
        assert_eq!(adapter2.calls.load(Ordering::Relaxed), 1);

        // 3) Mixed outcomes: seed 0 passes, seed 1+ is TargetNotReached -> runs all seeds.
        let dir3 = tempdir().unwrap();
        let store3 = RunStore::new(dir3.path().join("runs"));
        let adapter3 = CountingOutcomeAdapter {
            calls: AtomicUsize::new(0),
            seed0_only_target_not_reached: true,
        };
        let batch3 = execute_check_batch(&store3, &adapter3, &req, 3, Some(1), 3).unwrap();
        assert_eq!(batch3.records.len(), 3);
        assert_eq!(adapter3.calls.load(Ordering::Relaxed), 3);

        // 4) Prior failing seeds being replayed: does NOT fail fast even if seed 0 is TargetNotReached.
        let dir4 = tempdir().unwrap();
        let store4 = RunStore::new(dir4.path().join("runs"));
        let adapter4 = CountingOutcomeAdapter {
            calls: AtomicUsize::new(0),
            seed0_only_target_not_reached: false,
        };
        let batch4 = execute_check_batch_with_prior(
            &store4,
            &adapter4,
            &req,
            3,
            Some(1),
            1,
            None,
            &[(99, StrategyKind::Pct)],
        )
        .unwrap();
        assert_eq!(batch4.records.len(), 3);
        assert_eq!(adapter4.calls.load(Ordering::Relaxed), 3);
    }

    /// Fake worker whose schedule (event hash) and verdict are a pure function of
    /// `(seed, strategy, pctHorizon, conflictSites, first/lastConcurrentStep)`. It reports
    /// `10 + seed` steps, so a calibration taken from any run other than the canonical seed-0 run
    /// yields a different `pctHorizon`, and it fails iff `seed % 3 == 1` and `pctHorizon == 10`.
    #[derive(Default)]
    struct Ux07Adapter {
        force_pass: Mutex<HashSet<u64>>,
        harness_error: Mutex<HashSet<u64>>,
        salt: Mutex<HashSet<u64>>,
        calls: Mutex<Vec<(u64, StrategyKind, Option<u64>, bool)>>,
    }

    impl WorkerAdapter for Ux07Adapter {
        fn build_command(
            &self,
            req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            self.calls
                .lock()
                .unwrap()
                .push((req.seed, req.strategy, req.pct_horizon, req.pass_fast));
            if self.harness_error.lock().unwrap().contains(&req.seed) {
                return Ok(WorkerCommand {
                    program: "/nonexistent/rewind-ux07-worker".to_string(),
                    args: Vec::new(),
                    env: Vec::new(),
                    cwd: None,
                });
            }
            let salt = if self.salt.lock().unwrap().contains(&req.seed) { "salted" } else { "" };
            let key = format!(
                "{}|{}|{:?}|{}|{:?}|{:?}|{}",
                req.seed,
                req.strategy,
                req.pct_horizon,
                req.conflict_sites.join(","),
                req.first_concurrent_step,
                req.last_concurrent_step,
                salt
            );
            let fail = req.seed % 3 == 1
                && req.pct_horizon == Some(10)
                && !self.force_pass.lock().unwrap().contains(&req.seed);
            let steps = 10 + req.seed;
            let (result, code) = if fail {
                (
                    format!(
                        r#"{{"status":"fail","exitCode":1,"steps":{steps},"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"lost update","step":2,"thread":"T1","location":null,"deadlock":null,"divergence":null}}}}"#
                    ),
                    1,
                )
            } else {
                (
                    format!(
                        r#"{{"status":"pass","exitCode":0,"steps":{steps},"virtualTimeNs":0,"failure":null}}"#
                    ),
                    0,
                )
            };
            let script = format!(
                r#"run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$REWIND_CONFIG")
cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"c.py:1","res":"counter","detail":""}}
{{"step":2,"t":0,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"c.py:1","res":"counter","detail":"{key}"}}
EOF
cat > "$run_dir/.worker_result.json" <<'EOF'
{result}
EOF
exit {code}
"#
            );
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    fn ux07_hashes(batch: &CheckBatchResult) -> BTreeMap<(u64, String), String> {
        batch
            .records
            .iter()
            .map(|r| ((r.seed, r.strategy.to_string()), r.event_hash.clone()))
            .collect()
    }

    fn ux07_failing_seeds(batch: &CheckBatchResult) -> Vec<u64> {
        batch.failed_runs.iter().map(|r| r.seed).collect()
    }

    #[test]
    fn ux07_fresh_batch_from_seed_zero_keeps_seed_zero_as_the_counted_calibration_run() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = Ux07Adapter::default();
        let req = test_req(RunMode::Check, 0);

        let report =
            execute_check_batch_report(&store, &adapter, &req, 8, Some(2), 8, None, &[]).unwrap();
        assert_eq!(report.batch.records.len(), 8);
        assert_eq!(ux07_failing_seeds(&report.batch), vec![1, 4, 7]);
        // Exactly the schedules of the pre-fix driver: seed 0 uncalibrated and not pass-fast,
        // every other seed calibrated from it (pctHorizon = 10) and pass-fast; one run per seed.
        let mut calls = adapter.calls.lock().unwrap().clone();
        calls.sort_by_key(|c| c.0);
        let expected: Vec<(u64, StrategyKind, Option<u64>, bool)> = (0..8)
            .map(|s| {
                if s == 0 {
                    (0, StrategyKind::Pct, None, false)
                } else {
                    (s, StrategyKind::Pct, Some(10), true)
                }
            })
            .collect();
        assert_eq!(calls, expected);
        assert_eq!(store.list_runs(None, None, 0).unwrap().len(), 8);

        assert_eq!(report.provenance.calibration_runs.len(), 1);
        let cal = &report.provenance.calibration_runs[0];
        assert!(!cal.auxiliary);
        assert_eq!((cal.seed, cal.strategy), (0, StrategyKind::Pct));
        assert_eq!(cal.calibration.pct_horizon, Some(10));
        assert!(cal.aborted_reason.is_none());
        let seed0 = report.batch.records.iter().find(|r| r.seed == 0).unwrap();
        assert_eq!(cal.run_id, seed0.run_id);
        assert!(report.provenance.prior_failure_reruns.is_empty());

        // The effective calibration is recorded in run.json (and absent for the calibration run).
        assert!(seed0.perturbations.calibration.is_empty());
        let seed3 = report.batch.records.iter().find(|r| r.seed == 3).unwrap();
        let (_, seed3_dir) = store.resolve_run(&seed3.run_id).unwrap();
        let run_json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(seed3_dir.join("run.json")).unwrap())
                .unwrap();
        assert_eq!(run_json["calibration"]["pctHorizon"], 10);
        assert_eq!(run_json["calibration"]["firstConcurrentStep"], 2);
        assert_eq!(run_json["calibration"]["lastConcurrentStep"], 2);
        assert_eq!(run_json["inputsHash"], req.inputs_hash);
    }

    #[test]
    fn ux07_consecutive_identical_batches_give_identical_schedules_and_prior_failures_fail_again() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = Ux07Adapter::default();
        let req = test_req(RunMode::Check, 0);

        let first =
            execute_check_batch_report(&store, &adapter, &req, 8, Some(2), 8, None, &[]).unwrap();
        assert_eq!(ux07_failing_seeds(&first.batch), vec![1, 4, 7]);

        let prior = find_prior_failing_runs(&store, RuntimeKind::Python, "x.py::test_fn", 8).unwrap();
        assert_eq!(prior.len(), 3);
        let second =
            execute_check_batch_report(&store, &adapter, &req, 8, Some(2), 8, None, &prior)
                .unwrap();
        assert_eq!(second.batch.records.len(), 8);
        assert_eq!(ux07_failing_seeds(&second.batch), vec![1, 4, 7]);
        assert_eq!(ux07_hashes(&first.batch), ux07_hashes(&second.batch));

        let reruns = &second.provenance.prior_failure_reruns;
        assert_eq!(reruns.len(), 3);
        for rerun in reruns {
            assert_eq!(rerun.outcome, PriorRerunOutcome::FailedAgainSameSchedule, "{rerun:?}");
            let original = first.batch.failed_runs.iter().find(|r| r.seed == rerun.seed).unwrap();
            assert_eq!(rerun.prior_run_id, original.run_id);
            assert_eq!(rerun.prior_event_hash, original.event_hash);
            assert_eq!(rerun.new_event_hash, original.event_hash);
            assert_ne!(rerun.new_run_id, original.run_id);
        }
    }

    #[test]
    fn ux07_seed_outcome_is_independent_of_batch_start_and_size() {
        let dir0 = tempdir().unwrap();
        let store0 = RunStore::new(dir0.path().join("runs"));
        let reference = execute_check_batch_report(
            &store0,
            &Ux07Adapter::default(),
            &test_req(RunMode::Check, 0),
            8,
            Some(2),
            8,
            None,
            &[],
        )
        .unwrap();
        let reference_hashes = ux07_hashes(&reference.batch);

        // `--seed 4 --seeds 1`: calibrated from an auxiliary seed-0 run, reproduces seed 4's failure.
        let dir1 = tempdir().unwrap();
        let store1 = RunStore::new(dir1.path().join("runs"));
        let single = execute_check_batch_report(
            &store1,
            &Ux07Adapter::default(),
            &test_req(RunMode::Check, 4),
            1,
            Some(1),
            1,
            None,
            &[],
        )
        .unwrap();
        assert_eq!(single.batch.records.len(), 1);
        assert_eq!(single.batch.records[0].seed, 4);
        assert_eq!(ux07_failing_seeds(&single.batch), vec![4]);
        assert_eq!(
            single.batch.records[0].event_hash,
            reference_hashes[&(4, "pct".to_string())]
        );
        assert_eq!(single.provenance.calibration_runs.len(), 1);
        assert!(single.provenance.calibration_runs[0].auxiliary);

        // A batch starting at seed 4: same schedule per seed, auxiliary calibration not counted.
        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().join("runs"));
        let shifted = execute_check_batch_report(
            &store2,
            &Ux07Adapter::default(),
            &test_req(RunMode::Check, 4),
            4,
            Some(2),
            4,
            None,
            &[],
        )
        .unwrap();
        assert_eq!(shifted.batch.records.len(), 4);
        assert_eq!(shifted.batch.outcome_breakdown().valid_runs(), 4);
        assert_eq!(ux07_failing_seeds(&shifted.batch), vec![4, 7]);
        for (pair, hash) in ux07_hashes(&shifted.batch) {
            assert_eq!(hash, reference_hashes[&pair], "seed {pair:?}");
        }
        let cal = &shifted.provenance.calibration_runs[0];
        assert!(cal.auxiliary);
        assert_eq!((cal.seed, cal.strategy), (0, StrategyKind::Pct));
        assert!(shifted.batch.records.iter().all(|r| r.run_id != cal.run_id && r.seed != 0));
        assert!(store2.resolve_run(&cal.run_id).is_ok(), "auxiliary run is kept in the store");
    }

    #[test]
    fn ux07_prior_failure_reruns_report_passed_invalid_and_changed_schedules_honestly() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = Ux07Adapter::default();
        let req = test_req(RunMode::Check, 0);

        let first =
            execute_check_batch_report(&store, &adapter, &req, 11, Some(2), 11, None, &[]).unwrap();
        assert_eq!(ux07_failing_seeds(&first.batch), vec![1, 4, 7, 10]);

        adapter.salt.lock().unwrap().insert(1);
        adapter.force_pass.lock().unwrap().insert(4);
        adapter.harness_error.lock().unwrap().insert(7);
        let prior = find_prior_failing_runs(&store, RuntimeKind::Python, "x.py::test_fn", 11).unwrap();
        let second =
            execute_check_batch_report(&store, &adapter, &req, 11, Some(2), 11, None, &prior)
                .unwrap();
        let outcomes: BTreeMap<u64, PriorRerunOutcome> = second
            .provenance
            .prior_failure_reruns
            .iter()
            .map(|r| (r.seed, r.outcome))
            .collect();
        assert_eq!(
            outcomes,
            BTreeMap::from([
                (1, PriorRerunOutcome::FailedAgainDifferentSchedule),
                (4, PriorRerunOutcome::Passed),
                (7, PriorRerunOutcome::Invalid),
                (10, PriorRerunOutcome::FailedAgainSameSchedule),
            ])
        );
        let invalid = second
            .provenance
            .prior_failure_reruns
            .iter()
            .find(|r| r.seed == 7)
            .unwrap();
        assert_eq!(invalid.new_outcome_class, OutcomeClass::HarnessError);

        // A harness-error calibration run stops a batch without prior pairs, and says why,
        // both when the calibration run is requested and when it is auxiliary.
        for start in [0, 5] {
            let dir_h = tempdir().unwrap();
            let store_h = RunStore::new(dir_h.path().join("runs"));
            let broken = Ux07Adapter::default();
            broken.harness_error.lock().unwrap().insert(0);
            let report = execute_check_batch_report(
                &store_h,
                &broken,
                &test_req(RunMode::Check, start),
                4,
                Some(1),
                4,
                None,
                &[],
            )
            .unwrap();
            assert_eq!(report.batch.records.len(), 1);
            assert_eq!(broken.calls.lock().unwrap().len(), 1);
            let cal = &report.provenance.calibration_runs[0];
            assert_eq!(cal.auxiliary, start != 0);
            assert_eq!(cal.outcome_class, OutcomeClass::HarnessError);
            assert!(cal.aborted_reason.as_deref().is_some_and(|r| r.contains("HarnessError")));
        }
    }

    #[test]
    fn cap_redundant_cluster_traces_prunes_bulky_duplicates_and_preserves_clustering() {
        let _keep_lock = KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut bulky_events = Vec::new();
        for step in 1..=12000u64 {
            bulky_events.push(CanonicalEvent {
                step,
                t: step * 10,
                tid: "T1".to_string(),
                kind: EventKind::MemRead,
                op: "read".to_string(),
                loc: "Noise.java:10".to_string(),
                res: "x".to_string(),
                detail: String::new(),
            });
        }
        bulky_events.push(CanonicalEvent {
            step: 12001,
            t: 120010,
            tid: "T1".to_string(),
            kind: EventKind::Step,
            op: "assert".to_string(),
            loc: "Bug.java:42".to_string(),
            res: "fail".to_string(),
            detail: String::new(),
        });
        let bulky_bytes = crate::events::serialize_events(&bulky_events).unwrap();
        assert!(bulky_bytes.len() as u64 > BULKY_EVENTS_THRESHOLD_BYTES);
        let event_hash = crate::events::compute_event_hash(&bulky_bytes);

        let mut records = Vec::new();
        for seed in 0..5u64 {
            let (run_id, run_dir) = store.allocate_run_dir(&format!("dup_{seed}")).unwrap();
            fs::write(run_dir.join("events.jsonl"), &bulky_bytes).unwrap();
            let rec = RunRecord {
                format_version: 1,
                run_id,
                runtime: RuntimeKind::Jvm,
                runtime_version: "21".to_string(),
                target: "Suite#test".to_string(),
                command: vec!["java".to_string()],
                inputs_hash: "sha256:00".to_string(),
                strategy: StrategyKind::Pct,
                seed,
                depth: 3,
                max_steps: 10000,
                timeout_virtual_ns: 1_000_000_000,
                parent_run_id: None,
                fork_from_step: None,
                status: RunStatus::Fail,
                exit_code: 1,
                steps: bulky_events.len() as u64,
                virtual_time_ns: 0,
                event_count: bulky_events.len() as u64,
                event_hash: event_hash.clone(),
                failure: Some(FailureInfo {
                    kind: "assertion_error".to_string(),
                    message: "expected 1 got 2".to_string(),
                    step: Some(12001),
                    thread: Some("T1".to_string()),
                    location: None,
                    deadlock: None,
                    divergence: None,
                }),
                started_at_utc: "2026-12-10T00:00:00Z".to_string(),
                duration_ms: 1,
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
            };
            store.write_run_record(&run_dir, &rec).unwrap();
            records.push(rec);
        }

        let batch = finalize_batch_records_with_options(&store, records, 1, false);
        assert_eq!(batch.failed_runs.len(), 5);

        for (idx, rec) in batch.failed_runs.iter().enumerate() {
            let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
            assert!(run_dir.join("run.json").is_file());
            if idx < MAX_FULL_TRACES_PER_CLUSTER {
                assert!(
                    run_dir.join("events.jsonl").is_file(),
                    "representative {idx} should retain events.jsonl"
                );
            } else {
                assert!(
                    !run_dir.join("events.jsonl").exists(),
                    "duplicate {idx} should have bulky events.jsonl pruned"
                );
                assert!(
                    run_dir.join(".cluster_frames.json").is_file(),
                    "duplicate {idx} should preserve .cluster_frames.json"
                );
            }
        }

        let report = crate::cluster::cluster_runs(
            &store,
            &batch.failed_runs,
            &std::collections::BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(report.distinct_bugs, 1);
        assert_eq!(report.clusters.len(), 1);
        assert_eq!(report.clusters[0].count, 5);
    }

    #[test]
    fn missing_worker_result_classifies_linkage_corruption_as_instrumentation_abort() {
        let _no_cache_guard = lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        struct LinkageCrashAdapter {
            err_line: &'static str,
        }
        impl WorkerAdapter for LinkageCrashAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = format!(
                    "echo '{}' >&2\nexit 1\n",
                    self.err_line
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        for (seed, err_line) in [
            (
                0,
                "java.lang.IncompatibleClassChangeError: Class Foo does not implement Collection",
            ),
            (
                1,
                "java.lang.VerifyError: Bad type on operand stack in method Bar.baz",
            ),
        ] {
            let mut req = test_req(RunMode::Check, seed);
            req.no_cache = true;
            let adapter = LinkageCrashAdapter { err_line };
            let out = execute_single_run_detailed(&store, &adapter, &req).unwrap();
            assert_eq!(out.record.status, RunStatus::UnmanagedError);
            assert_eq!(
                classify_outcome(&out.record),
                OutcomeClass::InstrumentationAbort
            );
            assert_eq!(out.record.valid_completion, Some(false));
            assert_eq!(out.record.replayable, Some(false));
            let blocker = out.record.first_blocker.as_ref().expect("first_blocker");
            assert_eq!(blocker.phase, "instrumentation");
            assert_eq!(blocker.exception_type.as_deref(), Some("LinkageError"));
            assert!(blocker.message.contains(err_line));
            let breakdown = OutcomeBreakdown::from_records(&[out.record]);
            assert_eq!(breakdown.valid_runs(), 0);
            assert_eq!(breakdown.instrumentation_abort, 1);
        }
    }

    #[test]
    fn missing_worker_result_classifies_test_assertion_failure_as_target_failure() {
        let _no_cache_guard = lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        struct AssertionCrashAdapter {
            err_line: &'static str,
        }
        impl WorkerAdapter for AssertionCrashAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = format!(
                    "echo '{}' >&2\nexit 1\n",
                    self.err_line
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        for (seed, err_line) in [
            (
                0,
                "org.opentest4j.AssertionFailedError: expected: <1> but was: <2>",
            ),
            (
                1,
                "FAILED: com.acme.ServiceTest#testRetry expected true",
            ),
        ] {
            let mut req = test_req(RunMode::Check, seed);
            req.no_cache = true;
            let adapter = AssertionCrashAdapter { err_line };
            let out = execute_single_run_detailed(&store, &adapter, &req).unwrap();
            assert_eq!(out.record.status, RunStatus::Fail);
            assert_eq!(classify_outcome(&out.record), OutcomeClass::TargetFailure);
            assert_eq!(out.record.target_entry, Some(true));
            assert_eq!(out.record.assertion_entry, Some(true));
            assert_eq!(out.record.valid_completion, Some(true));
            assert_eq!(out.record.replayable, Some(false));
            assert_eq!(
                out.record.failure.as_ref().map(|f| f.kind.as_str()),
                Some("assertion_failure")
            );
            let breakdown = OutcomeBreakdown::from_records(&[out.record]);
            assert_eq!(breakdown.valid_runs(), 1);
            assert_eq!(breakdown.target_failure, 1);
            assert_eq!(breakdown.harness_error, 0);
        }
    }

    #[test]
    fn worker_result_telemetry_and_blockers_propagate_and_skip_cache() {
        let _no_cache_guard = lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        struct TelemetryAdapter;
        impl WorkerAdapter for TelemetryAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")
printf '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}\n' > "$run_dir/events.jsonl"
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
if [ "$seed" = "0" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetEntry":true,"assertionEntry":true,"causalBoundaryReached":true,"validCompletion":true,"faultTelemetry":{"configured":true,"targetCallReached":true,"faultMatched":true,"faultInjected":true,"matchedRules":["r1"],"observedCalls":["rpc.Call"]}}
EOF
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetEntry":true,"assertionEntry":false,"validCompletion":false,"firstBlocker":{"phase":"rpc","className":"com.acme.Client","exceptionType":"StatusRuntimeException","message":"unavailable","stackTop":"Client.java:12"}}
EOF
fi
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let req0 = test_req(RunMode::Check, 0);
        let out0 = execute_single_run_detailed(&store, &TelemetryAdapter, &req0).unwrap();
        assert_eq!(out0.record.target_entry, Some(true));
        assert_eq!(out0.record.assertion_entry, Some(true));
        assert_eq!(out0.record.causal_boundary_reached, Some(true));
        assert_eq!(out0.record.valid_completion, Some(true));
        assert!(out0.record.first_blocker.is_none());
        let tel = out0.record.fault_telemetry.as_ref().expect("fault_telemetry");
        assert!(tel.configured);
        assert!(tel.fault_injected);
        assert_eq!(tel.matched_rules, vec!["r1".to_string()]);
        assert_eq!(tel.observed_calls, vec!["rpc.Call".to_string()]);

        // Valid completion without blocker IS cached and restores new telemetry fields on hit.
        let out0_hit = execute_single_run_detailed(&store, &TelemetryAdapter, &req0).unwrap();
        assert!(out0_hit.cache_hit);
        assert_eq!(out0_hit.record.target_entry, Some(true));
        assert_eq!(out0_hit.record.assertion_entry, Some(true));
        assert_eq!(out0_hit.record.causal_boundary_reached, Some(true));
        assert_eq!(out0_hit.record.valid_completion, Some(true));

        // Non-empty fault_specs MUST skip both cache lookup and cache write.
        let mut req_fault = test_req(RunMode::Check, 0);
        req_fault.perturbations.fault_specs = vec![crate::fault_spec::parse_inline_fault_rule(
            "http:api.example.com=status_code:503",
        )
        .unwrap()];
        let out_fault1 = execute_single_run_detailed(&store, &TelemetryAdapter, &req_fault).unwrap();
        assert!(!out_fault1.cache_hit);
        let out_fault2 = execute_single_run_detailed(&store, &TelemetryAdapter, &req_fault).unwrap();
        assert!(!out_fault2.cache_hit);

        // valid_completion=false + first_blocker=Some(...) propagates and MUST NOT be cached.
        let req1 = test_req(RunMode::Check, 1);
        let out1 = execute_single_run_detailed(&store, &TelemetryAdapter, &req1).unwrap();
        assert!(!out1.cache_hit);
        assert_eq!(out1.record.target_entry, Some(true));
        assert_eq!(out1.record.assertion_entry, Some(false));
        assert_eq!(out1.record.valid_completion, Some(false));
        let blocker = out1.record.first_blocker.as_ref().expect("first_blocker");
        assert_eq!(blocker.phase, "rpc");
        assert_eq!(blocker.class_name.as_deref(), Some("com.acme.Client"));
        assert_eq!(
            blocker.exception_type.as_deref(),
            Some("StatusRuntimeException")
        );

        let out1_second = execute_single_run_detailed(&store, &TelemetryAdapter, &req1).unwrap();
        assert!(!out1_second.cache_hit);
    }

    #[test]
    fn missing_worker_result_scans_long_stderr_and_stdout_logs_and_marks_synthesized_unreplayable() {
        let _no_cache_guard = lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        struct ScriptCrashAdapter {
            script: String,
        }
        impl WorkerAdapter for ScriptCrashAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), self.script.clone()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        // 1. Linkage corruption buried >20 stack lines before end of stderr.log
        let mut stack_frames = String::new();
        for i in 0..25 {
            stack_frames.push_str(&format!("printf '\tat com.example.Frame.m{i}(Frame.java:{i})\\n' >&2\n"));
        }
        let linkage_script = format!(
            "printf 'java.lang.VerifyError: Bad type on operand stack\\n' >&2\n{stack_frames}exit 1\n"
        );
        let mut req0 = test_req(RunMode::Check, 0);
        req0.no_cache = true;
        let out_linkage = execute_single_run_detailed(
            &store,
            &ScriptCrashAdapter {
                script: linkage_script,
            },
            &req0,
        )
        .unwrap();
        assert_eq!(out_linkage.record.status, RunStatus::UnmanagedError);
        assert_eq!(
            classify_outcome(&out_linkage.record),
            OutcomeClass::InstrumentationAbort
        );
        assert_eq!(out_linkage.record.replayable, Some(false));

        // 2. AssertionError buried >20 stack lines before end of stderr.log -> TargetFailure, replayable=false
        let assertion_script = format!(
            "printf 'java.lang.AssertionError: expected 1 but got 2\\n' >&2\n{stack_frames}exit 1\n"
        );
        let mut req1 = test_req(RunMode::Check, 1);
        req1.no_cache = true;
        let out_assertion = execute_single_run_detailed(
            &store,
            &ScriptCrashAdapter {
                script: assertion_script,
            },
            &req1,
        )
        .unwrap();
        assert_eq!(out_assertion.record.status, RunStatus::Fail);
        assert_eq!(
            classify_outcome(&out_assertion.record),
            OutcomeClass::TargetFailure
        );
        assert_eq!(out_assertion.record.replayable, Some(false));
        assert_eq!(
            out_assertion.record.failure.as_ref().map(|f| f.kind.as_str()),
            Some("assertion_failure")
        );

        // 3. Stdout-only TestNG FAILED line (even with non-empty benign stderr) -> TargetFailure, replayable=false
        let stdout_testng_script = concat!(
            "printf 'WARNING: benign stderr notice\\n' >&2\n",
            "printf 'FAILED: com.example.MyTest.testFoo\\n'\n",
            "exit 1\n"
        )
        .to_string();
        let mut req2 = test_req(RunMode::Check, 2);
        req2.no_cache = true;
        let out_testng = execute_single_run_detailed(
            &store,
            &ScriptCrashAdapter {
                script: stdout_testng_script,
            },
            &req2,
        )
        .unwrap();
        assert_eq!(out_testng.record.status, RunStatus::Fail);
        assert_eq!(classify_outcome(&out_testng.record), OutcomeClass::TargetFailure);
        assert_eq!(out_testng.record.replayable, Some(false));

        // 4. Generic "Bootstrap FAILED: could not init" must NOT be classified as TargetFailure
        let bootstrap_script = "printf 'Bootstrap FAILED: could not init\\n' >&2\nexit 1\n".to_string();
        let mut req3 = test_req(RunMode::Check, 3);
        req3.no_cache = true;
        let out_bootstrap = execute_single_run_detailed(
            &store,
            &ScriptCrashAdapter {
                script: bootstrap_script,
            },
            &req3,
        )
        .unwrap();
        assert_eq!(out_bootstrap.record.status, RunStatus::HarnessError);
        assert_eq!(
            classify_outcome(&out_bootstrap.record),
            OutcomeClass::HarnessError
        );
    }

    #[test]
    fn dst_clock_uses_eastern_unless_timezone_is_explicit() {
        let mut req = test_req(RunMode::Check, 1);
        req.perturbations.clock_epoch = Some(crate::schema::ClockEpoch::Dst);
        assert_eq!(normalize_run_env_defaults(&req).1, "America/New_York");
        req.timezone = "Europe/Paris".into();
        assert_eq!(normalize_run_env_defaults(&req).1, "Europe/Paris");
    }

    #[test]
    fn tz_locale_chaos_reach_worker_config_record_and_cache_key() {
        use crate::prng::perturbation_caps::{chaos_locale_for_seed, chaos_timezone_for_seed};
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut req = test_req(RunMode::Check, 4);
        req.runtime = RuntimeKind::Jvm;
        req.perturbations.tz_chaos = true;
        req.perturbations.locale_chaos = true;
        let prepared = prepare_run(&store, &req).unwrap();
        assert_eq!(prepared.timezone, chaos_timezone_for_seed(4));
        assert_eq!(prepared.worker_config.timezone, chaos_timezone_for_seed(4));
        assert_eq!(prepared.worker_config.locale, chaos_locale_for_seed(4));
        assert_ne!(prepared.timezone, DEFAULT_TIMEZONE);

        let key = |r: &RunRequest| check_result_cache(&store, r, "").unwrap().0.unwrap().1;
        let mut pinned = req.clone();
        pinned.timezone = "Europe/Paris".into();
        assert_ne!(key(&req), key(&pinned), "effective zone must be part of the cache key");
        let mut off = req.clone();
        off.perturbations.tz_chaos = false;
        off.perturbations.locale_chaos = false;
        let prepared_off = prepare_run(&store, &off).unwrap();
        assert_eq!(prepared_off.timezone, DEFAULT_TIMEZONE);
        assert_eq!(prepared_off.locale, DEFAULT_LOCALE);
    }

    #[test]
    fn parent_cache_reuses_validated_trace_and_invalidates_on_resize() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("events.jsonl");
        let line = r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}"#;
        fs::write(&file, format!("{line}\n")).unwrap();
        let first = cached_parent_events(&file).unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &first,
            &cached_parent_events(&file).unwrap()
        ));
        fs::write(&file, format!("{line}\n{line}\n")).unwrap();
        assert!(!std::sync::Arc::ptr_eq(
            &first,
            &cached_parent_events(&file).unwrap()
        ));
    }

    #[cfg(unix)]
    #[test]
    fn fast_group_timeout() {
        use std::os::unix::process::CommandExt;
        use std::time::Duration;
        let child = Command::new("sh")
            .args(["-c", "sleep 10 & wait"])
            .process_group(0)
            .spawn()
            .unwrap();
        let mut guard = ChildKillGuard::from_child(child);
        let start = Instant::now();
        assert!(matches!(
            guard.wait_with_timeout(Duration::from_millis(5)).unwrap(),
            WaitOutcome::TimedOut
        ));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    fn kill_group_test_pid_alive(pid: i32) -> bool {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        unsafe { kill(pid, 0) == 0 }
    }

    #[cfg(unix)]
    fn kill_group_test_gone_within(pid: i32, limit: std::time::Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if !kill_group_test_pid_alive(pid) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        !kill_group_test_pid_alive(pid)
    }

    /// Spawns `sh -c <script>` (stdin piped, stdout piped), optionally as a group leader like the cold and
    /// warm workers, and returns it with the pid of the background `sleep` it printed.
    #[cfg(unix)]
    fn kill_group_test_spawn(script: &str, own_group: bool) -> (std::process::Child, i32) {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if own_group {
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let grandchild: i32 = line.trim().parse().unwrap();
        assert!(kill_group_test_pid_alive(grandchild));
        (child, grandchild)
    }

    /// F-RTSOUND-18: a worker that ended on its own (self-halt after an abort, teardown deadline, wall guard)
    /// must not leave its subprocesses running: the group is killed although the leader already exited.
    #[cfg(unix)]
    #[test]
    fn kill_group_reaches_descendants_after_leader_exited() {
        use std::time::Duration;
        // Cold path: wait_with_timeout observes the exit and reaps the leader, then the guard is dropped.
        let (child, grandchild) = kill_group_test_spawn("sleep 300 & echo $!; exit 0", true);
        let mut guard = ChildKillGuard::from_group_leader(child);
        assert!(matches!(
            guard.wait_with_timeout(Duration::from_secs(30)).unwrap(),
            WaitOutcome::Exited(_)
        ));
        guard.kill_and_reap();
        assert!(
            kill_group_test_gone_within(grandchild, Duration::from_secs(10)),
            "grandchild {grandchild} survived its reaped group leader"
        );

        // Warm path: the leader exits (EOF) and is still unreaped when kill_and_reap runs.
        let (child, grandchild) = kill_group_test_spawn("sleep 300 & echo $!; read x; exit 0", true);
        let pid = child.id();
        let mut guard = ChildKillGuard::from_child(child);
        assert!(guard.group_leader, "a live process_group(0) child is detected as a group leader");
        guard.close_stdin();
        let deadline = Instant::now() + Duration::from_secs(30);
        while child_group::exited_unreaped(pid) == Some(false) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        guard.kill_and_reap();
        assert!(
            kill_group_test_gone_within(grandchild, Duration::from_secs(10)),
            "grandchild {grandchild} survived kill_and_reap of its exited group leader"
        );
    }

    /// F-RTSOUND-18 guard: a child spawned without its own process group never triggers a group kill.
    #[cfg(unix)]
    #[test]
    fn kill_group_skipped_for_child_without_own_group() {
        use std::time::Duration;
        let (child, grandchild) = kill_group_test_spawn("sleep 300 & echo $!; exec sleep 300", false);
        let mut guard = ChildKillGuard::from_child(child);
        assert!(!guard.group_leader, "a child in our own group is not a group leader");
        guard.kill_and_reap();
        let survived = kill_group_test_pid_alive(grandchild);
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        unsafe {
            kill(grandchild, 9);
        }
        assert!(survived, "only the child itself is killed, not processes of our own group");
        assert!(kill_group_test_gone_within(grandchild, Duration::from_secs(10)));
    }

    #[cfg(unix)]
    #[test]
    fn ag_rust_07_wait_with_timeout_rejects_overflow_without_panicking() {
        use std::os::unix::process::CommandExt;
        use std::time::Duration;
        let child = Command::new("sh")
            .args(["-c", "sleep 30"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let mut guard = ChildKillGuard::from_group_leader(child);
        let err = guard
            .wait_with_timeout(Duration::from_secs(u64::MAX))
            .expect_err("overflowing timeout must return Err, not panic");
        assert!(
            err.to_string().contains("exceeds representable Instant"),
            "{err}"
        );
        assert!(
            kill_group_test_gone_within(pid, Duration::from_secs(10)),
            "child must be killed and reaped when timeout overflows"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ag_rust_06_wait_kills_group_descendants_when_leader_exits() {
        use std::time::Duration;
        let (child, grandchild) = kill_group_test_spawn("sleep 300 & echo $!; exit 0", true);
        let mut guard = ChildKillGuard::from_group_leader(child);
        let status = guard.wait().unwrap();
        assert!(status.success());
        assert!(
            kill_group_test_gone_within(grandchild, Duration::from_secs(10)),
            "grandchild {grandchild} survived ChildKillGuard::wait"
        );
    }

    #[test]
    fn parent_events_cache_tracks_hits_misses_and_evicts_lru() {
        let dir = tempdir().unwrap();
        let line = r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}"#;
        let f1 = dir.path().join("e1.jsonl");
        let f2 = dir.path().join("e2.jsonl");
        let f3 = dir.path().join("e3.jsonl");
        fs::write(&f1, format!("{line}\n")).unwrap();
        fs::write(&f2, format!("{line}\n")).unwrap();
        fs::write(&f3, format!("{line}\n")).unwrap();

        let cache = ParentEventsCache::new(2);
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);

        let a1 = cache.get_or_load(&f1).unwrap();
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 0);
        assert_eq!(cache.len(), 1);

        let a2 = cache.get_or_load(&f2).unwrap();
        assert_eq!(cache.misses(), 2);
        assert_eq!(cache.hits(), 0);
        assert_eq!(cache.len(), 2);

        // Hit f1 moves f1 to MRU so f2 becomes LRU.
        let a1_hit = cache.get_or_load(&f1).unwrap();
        assert!(std::sync::Arc::ptr_eq(&a1, &a1_hit));
        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.misses(), 2);

        // Loading f3 evicts f2 (LRU), keeping f1 cached.
        let _a3 = cache.get_or_load(&f3).unwrap();
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.misses(), 3);

        let a1_still_cached = cache.get_or_load(&f1).unwrap();
        assert!(std::sync::Arc::ptr_eq(&a1, &a1_still_cached));
        assert_eq!(cache.hits(), 2);

        // f2 was evicted, so loading it again misses and yields a new Arc.
        let a2_reload = cache.get_or_load(&f2).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&a2, &a2_reload));
        assert_eq!(cache.misses(), 4);

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn parent_events_cache_single_flight_coalesces_concurrent_loads() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("events.jsonl");
        let line = r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}"#;
        fs::write(&file, format!("{line}\n")).unwrap();

        let cache = std::sync::Arc::new(ParentEventsCache::new(4));
        let load_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));

        let mut handles = Vec::with_capacity(6);
        for _ in 0..6 {
            let cache = std::sync::Arc::clone(&cache);
            let file = file.clone();
            let load_count = std::sync::Arc::clone(&load_count);
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                cache
                    .get_or_load_with(&file, |p| {
                        load_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(30));
                        read_and_validate_events(p).map(|(evs, _)| evs)
                    })
                    .unwrap()
            }));
        }

        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(load_count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 5);
        for r in &results[1..] {
            assert!(std::sync::Arc::ptr_eq(&results[0], r));
        }
    }

    #[test]
    fn parent_events_cache_invalidates_replaced_file_with_same_len_and_mtime() {
        use std::io::Write;

        let dir = tempdir().unwrap();
        let file = dir.path().join("events.jsonl");
        let line_a = r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"aaa"}"#;
        let line_b = r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"bbb"}"#;
        let line_c = r#"{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ccc"}"#;
        assert_eq!(line_a.len(), line_b.len());
        assert_eq!(line_a.len(), line_c.len());

        fs::write(&file, format!("{line_a}\n")).unwrap();
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();

        let cache = ParentEventsCache::new(4);
        let first = cache.get_or_load(&file).unwrap();
        assert_eq!(first[0].detail, "aaa");

        // In-place overwrite with equal length and restored original mtime.
        {
            let mut f = File::options()
                .write(true)
                .truncate(true)
                .open(&file)
                .unwrap();
            f.write_all(format!("{line_b}\n").as_bytes()).unwrap();
            f.sync_all().unwrap();
            f.set_modified(mtime).unwrap();
        }
        assert_eq!(fs::metadata(&file).unwrap().len(), (line_a.len() + 1) as u64);
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), mtime);

        let second = cache.get_or_load(&file).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(second[0].detail, "bbb");

        // Atomic rename replacement with equal length and restored original mtime.
        let tmp = dir.path().join("events.jsonl.tmp");
        {
            let mut f = File::create(&tmp).unwrap();
            f.write_all(format!("{line_c}\n").as_bytes()).unwrap();
            f.sync_all().unwrap();
            f.set_modified(mtime).unwrap();
        }
        fs::rename(&tmp, &file).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), mtime);

        let third = cache.get_or_load(&file).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&second, &third));
        assert_eq!(third[0].detail, "ccc");

        // Large file (> SAMPLE_LEN * 3) with only middle bytes changed and restored mtime.
        let large_file = dir.path().join("large_events.jsonl");
        let make_large = |mid_detail: &str| {
            let mut out = String::new();
            for step in 0..160 {
                let detail = if step == 80 { mid_detail } else { "aaa" };
                out.push_str(&format!(
                    r#"{{"step":{step},"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"{detail}"}}"#
                ));
                out.push('\n');
            }
            out
        };
        let large_a = make_large("aaa");
        let large_b = make_large("bbb");
        assert_eq!(large_a.len(), large_b.len());
        assert!(large_a.len() > 4096 * 3);
        fs::write(&large_file, &large_a).unwrap();
        let large_mtime = fs::metadata(&large_file).unwrap().modified().unwrap();

        let large_first = cache.get_or_load(&large_file).unwrap();
        assert_eq!(large_first[80].detail, "aaa");

        {
            let mut f = File::options()
                .write(true)
                .truncate(true)
                .open(&large_file)
                .unwrap();
            f.write_all(large_b.as_bytes()).unwrap();
            f.sync_all().unwrap();
            f.set_modified(large_mtime).unwrap();
        }
        assert_eq!(
            fs::metadata(&large_file).unwrap().modified().unwrap(),
            large_mtime
        );

        let large_second = cache.get_or_load(&large_file).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&large_first, &large_second));
        assert_eq!(large_second[80].detail, "bbb");
    }

    #[test]
    fn probe_outcome_slot_96_byte_roundtrip_and_file_io() {
        assert_eq!(
            std::mem::size_of::<[u8; PROBE_OUTCOME_SLOT_SIZE]>(),
            96
        );
        let hex_digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let prefixed_digest = format!("sha256:{hex_digest}");
        let parsed = ProbeOutcomeSlot::parse_event_hash_bytes(&prefixed_digest);
        assert_eq!(parsed[0], 0x01);
        assert_eq!(parsed[31], 0xef);
        assert_eq!(ProbeOutcomeSlot::parse_event_hash_bytes("bad-hex"), [0u8; 32]);

        let mut rec = RunRecord {
            format_version: 1,
            run_id: "r1".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "T#m".to_string(),
            command: vec![],
            inputs_hash: "sha256:in".to_string(),
            strategy: StrategyKind::Guided,
            seed: 42,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 77,
            virtual_time_ns: 9_500,
            event_count: 14,
            event_hash: prefixed_digest.clone(),
            failure: None,
            started_at_utc: "2026-01-01T00:00:00Z".to_string(),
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
            target_entry: None,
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
        let slot1 = ProbeOutcomeSlot::from_run_record(&rec, Some(19));
        assert_eq!(slot1.event_hash_hex(), prefixed_digest);
        assert_ne!(slot1.flags & PROBE_FLAG_TARGET_REACHED, 0);
        assert_ne!(slot1.flags & PROBE_FLAG_REPLAYABLE, 0);
        assert_ne!(slot1.flags & PROBE_FLAG_VALID_COMPLETION, 0);
        assert_ne!(slot1.flags & PROBE_FLAG_HAS_DECIDING_STEP, 0);

        let bytes1 = slot1.to_bytes();
        assert_eq!(bytes1.len(), 96);
        assert_eq!(&bytes1[0..8], PROBE_OUTCOME_SLOT_MAGIC);
        assert_eq!(ProbeOutcomeSlot::from_bytes(&bytes1).unwrap(), slot1);

        rec.status = RunStatus::Pass;
        rec.exit_code = 0;
        rec.seed = 99;
        rec.replayable = Some(false);
        let mut slot2 = ProbeOutcomeSlot::from_run_record(&rec, None);
        slot2.flags |= PROBE_FLAG_PASS_FAST;
        assert_eq!(slot2.flags & PROBE_FLAG_HAS_DECIDING_STEP, 0);
        assert_eq!(slot2.flags & PROBE_FLAG_REPLAYABLE, 0);

        let dir = tempdir().unwrap();
        let batch_path = dir.path().join("nested/slots.bin");
        ProbeOutcomeSlot::write_slots_to_file(&batch_path, &[slot1, slot2]).unwrap();
        let loaded = ProbeOutcomeSlot::read_slots_from_file(&batch_path).unwrap();
        assert_eq!(loaded, vec![slot1, slot2]);

        let random_path = dir.path().join("random_slots.bin");
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&random_path)
            .unwrap();
        ProbeOutcomeSlot::write_slot_at(&mut file, 1, &slot2).unwrap();
        ProbeOutcomeSlot::write_slot_at(&mut file, 0, &slot1).unwrap();
        assert_eq!(ProbeOutcomeSlot::read_slot_at(&mut file, 0).unwrap(), slot1);
        assert_eq!(ProbeOutcomeSlot::read_slot_at(&mut file, 1).unwrap(), slot2);
    }

    #[cfg(unix)]
    #[test]
    fn child_kill_guard_pipe_eof_wakes_immediately() {
        use std::time::Duration;
        let mut child = Command::new("sh")
            .args(["-c", "sleep 0.02"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut guard = ChildKillGuard::from_child(child);
        guard.attach_exit_pipe_watcher(stdout);
        let start = Instant::now();
        let outcome = guard.wait_with_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(outcome, WaitOutcome::Exited(s) if s.success()));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn replay_worker_config_emits_replay_reseed_after_step_only_for_fork_children() {
        struct CaptureConfigAdapter {
            captured_config: Mutex<Option<String>>,
        }

        impl WorkerAdapter for CaptureConfigAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let raw = fs::read_to_string(config_path)?;
                *self.captured_config.lock().unwrap() = Some(raw);
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
printf '%s\n' '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let make_run_record = |run_id: &str,
                               parent_run_id: Option<String>,
                               fork_from_step: Option<u64>,
                               seed: u64,
                               event_hash: String| RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: "x.py::test_fn".to_string(),
            command: vec![],
            inputs_hash: "sha256:abc".to_string(),
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id,
            fork_from_step,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash,
            failure: None,
            started_at_utc: "2026-01-01T00:00:00Z".to_string(),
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
        };

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let events_content = "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n";
        let event_hash = compute_event_hash(events_content.as_bytes());

        // 1. Fork child with fork_from_step = Some(39), child seed = 77, schedule.bin header seed = 11.
        let (fork_id, fork_dir) = store.allocate_run_dir("fork-child-39").unwrap();
        Schedule::new(11, Vec::new())
            .write_to_file(&fork_dir.join("schedule.bin"))
            .unwrap();
        fs::write(fork_dir.join("events.jsonl"), events_content).unwrap();
        let fork_rec = make_run_record(
            &fork_id,
            Some("parent-1".to_string()),
            Some(39),
            77,
            event_hash.clone(),
        );
        fs::write(
            fork_dir.join("run.json"),
            serde_json::to_string_pretty(&fork_rec).unwrap(),
        )
        .unwrap();

        let adapter = CaptureConfigAdapter {
            captured_config: Mutex::new(None),
        };
        let replay_rec = execute_single_run(
            &store,
            &adapter,
            &test_req(
                RunMode::Replay {
                    parent_run_id: fork_id.clone(),
                    parent_dir: fork_dir.clone(),
                },
                11,
            ),
        )
        .unwrap();
        assert_eq!(replay_rec.status, RunStatus::Pass);

        let cfg_raw = adapter.captured_config.lock().unwrap().take().unwrap();
        let val: serde_json::Value = serde_json::from_str(&cfg_raw).unwrap();
        assert_eq!(val["mode"], "replay");
        assert_eq!(val["replayReseedAfterStep"], 39);
        assert_eq!(val["seed"], 77);
        assert_eq!(
            Schedule::read_from_file(&fork_dir.join("schedule.bin"))
                .unwrap()
                .seed,
            11
        );

        // 2. Fork child with fork_from_step = Some(0) still emits replayReseedAfterStep: 0.
        let (fork0_id, fork0_dir) = store.allocate_run_dir("fork-child-0").unwrap();
        Schedule::new(11, Vec::new())
            .write_to_file(&fork0_dir.join("schedule.bin"))
            .unwrap();
        fs::write(fork0_dir.join("events.jsonl"), events_content).unwrap();
        let fork0_rec = make_run_record(
            &fork0_id,
            Some("parent-1".to_string()),
            Some(0),
            77,
            event_hash.clone(),
        );
        fs::write(
            fork0_dir.join("run.json"),
            serde_json::to_string_pretty(&fork0_rec).unwrap(),
        )
        .unwrap();

        let replay0_rec = execute_single_run(
            &store,
            &adapter,
            &test_req(
                RunMode::Replay {
                    parent_run_id: fork0_id,
                    parent_dir: fork0_dir,
                },
                11,
            ),
        )
        .unwrap();
        assert_eq!(replay0_rec.status, RunStatus::Pass);

        let cfg0_raw = adapter.captured_config.lock().unwrap().take().unwrap();
        let val0: serde_json::Value = serde_json::from_str(&cfg0_raw).unwrap();
        assert_eq!(val0["mode"], "replay");
        assert_eq!(val0["replayReseedAfterStep"], 0);
        assert_eq!(val0["seed"], 77);

        // 3. Non-fork run with fork_from_step = None does not emit replayReseedAfterStep.
        let (non_fork_id, non_fork_dir) = store.allocate_run_dir("non-fork").unwrap();
        Schedule::new(42, Vec::new())
            .write_to_file(&non_fork_dir.join("schedule.bin"))
            .unwrap();
        fs::write(non_fork_dir.join("events.jsonl"), events_content).unwrap();
        let non_fork_rec = make_run_record(&non_fork_id, None, None, 42, event_hash);
        fs::write(
            non_fork_dir.join("run.json"),
            serde_json::to_string_pretty(&non_fork_rec).unwrap(),
        )
        .unwrap();

        let non_fork_replay_rec = execute_single_run(
            &store,
            &adapter,
            &test_req(
                RunMode::Replay {
                    parent_run_id: non_fork_id,
                    parent_dir: non_fork_dir,
                },
                42,
            ),
        )
        .unwrap();
        assert_eq!(non_fork_replay_rec.status, RunStatus::Pass);

        let non_fork_cfg_raw = adapter.captured_config.lock().unwrap().take().unwrap();
        let non_fork_val: serde_json::Value = serde_json::from_str(&non_fork_cfg_raw).unwrap();
        assert_eq!(non_fork_val["mode"], "replay");
        assert!(non_fork_val.get("replayReseedAfterStep").is_none());
        assert_eq!(non_fork_val["seed"], 42);
    }

    #[test]
    fn strip_netns_command_wrapper_unwraps_unshare_and_preserves_metadata() {
        let wrapped = vec![
            "unshare".to_string(),
            "-rn".to_string(),
            "sh".to_string(),
            "-c".to_string(),
            NETNS_UNSHARE_SH_SCRIPT.to_string(),
            "_".to_string(),
            "/opt/venv/bin/python".to_string(),
            "-m".to_string(),
            "rewindpy.worker".to_string(),
            "--project-root".to_string(),
            "/tmp/proj".to_string(),
        ];
        let (inner, netns) = strip_netns_command_wrapper(&wrapped);
        assert!(netns);
        assert_eq!(
            inner,
            &[
                "/opt/venv/bin/python",
                "-m",
                "rewindpy.worker",
                "--project-root",
                "/tmp/proj"
            ]
        );

        let plain = vec!["/usr/bin/java".to_string(), "-jar".to_string(), "a.jar".to_string()];
        let (inner_plain, netns_plain) = strip_netns_command_wrapper(&plain);
        assert!(!netns_plain);
        assert_eq!(inner_plain, plain.as_slice());

        let mut rec = RunRecord {
            format_version: 1,
            run_id: "r1".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: "t.py::test_a".to_string(),
            command: wrapped,
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 1,
            depth: 2,
            max_steps: 100,
            timeout_virtual_ns: 1000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 1,
            virtual_time_ns: 10,
            event_count: 1,
            event_hash: "sha256:aa".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
            perturbations: PerturbationConfig {
                target_kind: Some("pytest".to_string()),
                preempt_on: Some("line".to_string()),
                ..PerturbationConfig::default()
            },
        };
        let policy = load_recorded_launch_policy(&rec, None);
        assert!(policy.netns);
        assert!(policy.no_warm_pool);
        assert_eq!(policy.target_kind.as_deref(), Some("pytest"));
        assert_eq!(policy.preempt_on.as_deref(), Some("line"));

        rec.command = plain;
        let policy2 = load_recorded_launch_policy(&rec, None);
        assert!(!policy2.netns);
        assert!(!policy2.no_warm_pool);
    }

    #[test]
    fn clock_epoch_ms_is_exported_cached_safely_and_loaded_into_launch_policy() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let mut req_default = test_req(RunMode::Check, 42);
        req_default.no_cache = false;
        let mut req_epoch = req_default.clone();
        req_epoch.perturbations.clock_epoch_ms = Some(1_750_000_000_000);

        struct EnvCheckAdapter;
        impl WorkerAdapter for EnvCheckAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cp "$cfg" "$run_dir/captured_config.json"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
if [ -n "${REWIND_CLOCK_EPOCH_MS:-}" ] && [ "${REWIND_CLOCK_EPOCH_MS}" -ge 1750000000000 ]; then
  echo "REWIND_CLOCK_EPOCH_MS=${REWIND_CLOCK_EPOCH_MS} REWIND_VIRTUAL_EPOCH_MS=${REWIND_VIRTUAL_EPOCH_MS}" > "$run_dir/seen_epoch.txt"
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"expired cert","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        // Cache a passing baseline without clock_epoch_ms, then ensure clock_epoch_ms bypasses the
        // pass cache and runs with both env vars and .worker_config.json clockEpochMs.
        let base_rec = execute_single_run(&store, &EnvCheckAdapter, &req_default).unwrap();
        assert_eq!(base_rec.status, RunStatus::Pass);

        let epoch_rec = execute_single_run(&store, &EnvCheckAdapter, &req_epoch).unwrap();
        assert_eq!(epoch_rec.status, RunStatus::Fail);
        assert_eq!(
            epoch_rec.perturbations.clock_epoch_ms,
            Some(1_750_000_000_000)
        );
        let (_, epoch_dir) = store.resolve_run(&epoch_rec.run_id).unwrap();
        let wc_raw = fs::read_to_string(epoch_dir.join("captured_config.json")).unwrap();
        let wc: serde_json::Value = serde_json::from_str(&wc_raw).unwrap();
        assert_eq!(wc["clockEpochMs"], 1_750_000_000_000_i64);
        let seen = fs::read_to_string(epoch_dir.join("seen_epoch.txt")).unwrap();
        assert!(seen.contains("REWIND_CLOCK_EPOCH_MS=1750000000000"));
        assert!(seen.contains("REWIND_VIRTUAL_EPOCH_MS=1750000000000"));

        let policy = load_recorded_launch_policy(&epoch_rec, Some(&epoch_dir));
        assert_eq!(policy.clock_epoch_ms, Some(1_750_000_000_000));

        // Legacy fallback when run.json lacked clockEpochMs but .worker_config.json kept it.
        fs::write(epoch_dir.join(".worker_config.json"), &wc_raw).unwrap();
        let mut legacy_rec = epoch_rec.clone();
        legacy_rec.perturbations.clock_epoch_ms = None;
        let legacy_policy = load_recorded_launch_policy(&legacy_rec, Some(&epoch_dir));
        assert_eq!(legacy_policy.clock_epoch_ms, Some(1_750_000_000_000));
    }

    #[test]
    fn resolve_and_validate_fork_from_step_handles_zero_and_legacy_metadata() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        // 1. Modern run.json with explicit steps: 0 rejects from_step > 0 even if schedule.bin has steps.
        let parent_zero_dir = dir.path().join("parent_zero");
        fs::create_dir_all(&parent_zero_dir).unwrap();
        Schedule::new(
            0,
            vec![
                crate::schedule::ScheduleStep {
                    thread_id: 0,
                    kind: crate::schedule::DecisionKind::Run,
                    clock_advance_ns: None,
                },
                crate::schedule::ScheduleStep {
                    thread_id: 1,
                    kind: crate::schedule::DecisionKind::Run,
                    clock_advance_ns: None,
                },
            ],
        )
        .write_to_file(&parent_zero_dir.join("schedule.bin"))
        .unwrap();
        let rec_zero = RunRecord {
            format_version: 1,
            run_id: "rz".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12".to_string(),
            target: "t.py::test_a".to_string(),
            command: vec!["python".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 1,
            depth: 2,
            max_steps: 100,
            timeout_virtual_ns: 1000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 0,
            virtual_time_ns: 0,
            event_count: 0,
            event_hash: "sha256:aa".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: None,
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
        };
        store.write_run_record(&parent_zero_dir, &rec_zero).unwrap();

        let err = prepare_run(
            &store,
            &test_req(
                RunMode::Fork {
                    parent_run_id: "rz".to_string(),
                    parent_dir: parent_zero_dir,
                    from_step: 1,
                },
                2,
            ),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("exceeds parent run rz's total steps (0)"), "{err}");

        // 2. Legacy run.json missing the "steps" key falls back to schedule.bin step count.
        let parent_legacy_dir = dir.path().join("parent_legacy");
        fs::create_dir_all(&parent_legacy_dir).unwrap();
        Schedule::new(
            0,
            vec![
                crate::schedule::ScheduleStep {
                    thread_id: 0,
                    kind: crate::schedule::DecisionKind::Run,
                    clock_advance_ns: None,
                },
                crate::schedule::ScheduleStep {
                    thread_id: 1,
                    kind: crate::schedule::DecisionKind::Run,
                    clock_advance_ns: None,
                },
                crate::schedule::ScheduleStep {
                    thread_id: 0,
                    kind: crate::schedule::DecisionKind::Run,
                    clock_advance_ns: None,
                },
            ],
        )
        .write_to_file(&parent_legacy_dir.join("schedule.bin"))
        .unwrap();
        let mut legacy_json = serde_json::to_value(&rec_zero).unwrap();
        legacy_json.as_object_mut().unwrap().remove("steps");
        legacy_json["runId"] = serde_json::Value::String("rleg".to_string());
        fs::write(
            parent_legacy_dir.join("run.json"),
            serde_json::to_string_pretty(&legacy_json).unwrap(),
        )
        .unwrap();

        assert_eq!(resolve_fork_parent_steps(None, &parent_legacy_dir), Some(3));
        assert!(prepare_run(
            &store,
            &test_req(
                RunMode::Fork {
                    parent_run_id: "rleg".to_string(),
                    parent_dir: parent_legacy_dir.clone(),
                    from_step: 3,
                },
                2,
            ),
        )
        .is_ok());
        let err_leg = prepare_run(
            &store,
            &test_req(
                RunMode::Fork {
                    parent_run_id: "rleg".to_string(),
                    parent_dir: parent_legacy_dir,
                    from_step: 4,
                },
                2,
            ),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(
            err_leg.contains("exceeds parent run rleg's total steps (3)"),
            "{err_leg}"
        );
    }

    #[test]
    fn finalize_and_execute_reject_contradictory_passing_worker_results() {
        let _no_cache_guard = lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        struct ContradictoryPassAdapter {
            mode: &'static str,
        }
        impl WorkerAdapter for ContradictoryPassAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let empty_hash = compute_event_hash(b"");
                let script = match self.mode {
                    "os_nonzero_after_pass_result" => r#"
cfg="$1"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"targetReached":true,"validCompletion":true}' > "$run_dir/.worker_result.json"
exit 2
"#.to_string(),
                    "result_nonzero_exit_code" => r#"
cfg="$1"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":1,"steps":1,"virtualTimeNs":10,"targetReached":true,"validCompletion":true}' > "$run_dir/.worker_result.json"
exit 0
"#.to_string(),
                    "result_with_failure" => r#"
cfg="$1"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"failure":{"kind":"exception","message":"boom","step":1}}' > "$run_dir/.worker_result.json"
exit 0
"#.to_string(),
                    "result_with_blocker" => r#"
cfg="$1"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"firstBlocker":{"phase":"before_each","message":"setup failed"}}' > "$run_dir/.worker_result.json"
exit 0
"#.to_string(),
                    "empty_events_file" => r#"
cfg="$1"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
: > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"targetReached":true}' > "$run_dir/.worker_result.json"
exit 0
"#.to_string(),
                    "pass_fast_empty_hash" => format!(
                        r#"
cfg="$1"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"eventCount":0,"eventHash":"{empty_hash}","targetReached":true}}' > "$run_dir/.worker_result.json"
exit 0
"#
                    ),
                    _ => unreachable!(),
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script,
                        "_".to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        for (seed, mode) in [
            (1, "os_nonzero_after_pass_result"),
            (2, "result_nonzero_exit_code"),
            (3, "result_with_failure"),
            (4, "result_with_blocker"),
            (5, "empty_events_file"),
            (6, "pass_fast_empty_hash"),
        ] {
            let mut req = test_req(RunMode::Check, seed);
            req.no_cache = true;
            req.pass_fast = mode == "pass_fast_empty_hash";
            let rec = execute_single_run(&store, &ContradictoryPassAdapter { mode }, &req).unwrap();
            assert_ne!(
                rec.status,
                RunStatus::Pass,
                "{mode} must never finalize as Pass: {rec:?}"
            );
            assert_ne!(rec.exit_code, 0, "{mode} must have non-zero exit_code");
            assert!(rec.failure.is_some(), "{mode} must attach failure info");
            assert_ne!(
                classify_outcome(&rec),
                OutcomeClass::TargetPass,
                "{mode} must not classify as TargetPass"
            );
        }
    }

    #[test]
    fn ambient_execution_overrides_bypass_cache_resolve_into_record_and_respect_scrub_env() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _no_cache_guard = lock_clear_no_cache();

        struct EnvRestore<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for EnvRestore<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let keys = [
            "REWIND_CLOCK_EPOCH_NS",
            "REWIND_CLOCK_EPOCH_MS",
            "REWIND_VIRTUAL_EPOCH_MS",
            "REWIND_CLOCK_EPOCH_PRESET",
            "REWIND_SLEEP_SCALE",
            "REWIND_QUEUE_DELAY_MS",
        ];
        let _restore = EnvRestore {
            saved: keys.iter().map(|&k| (k, std::env::var_os(k))).collect(),
        };
        for &k in &keys {
            std::env::remove_var(k);
        }

        struct AmbientAdapter {
            calls: AtomicUsize,
        }
        impl WorkerAdapter for AmbientAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let script = r#"
cfg="$1"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
printf '%s\n' '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
printf '%s\n' "NS=${REWIND_CLOCK_EPOCH_NS:-}" "MS=${REWIND_CLOCK_EPOCH_MS:-}" "PRESET=${REWIND_CLOCK_EPOCH_PRESET:-}" "SCALE=${REWIND_SLEEP_SCALE:-}" > "$run_dir/ambient.txt"
printf '%s\n' 'RWSCHED' > "$run_dir/schedule.bin"
printf '%s\n' '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":10,"targetReached":true,"targetEntry":true,"validCompletion":true,"failure":null}' > "$run_dir/.worker_result.json"
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        "_".to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = AmbientAdapter {
            calls: AtomicUsize::new(0),
        };
        let mut req = test_req(RunMode::Check, 11);
        req.no_cache = false;

        // Prime clean baseline pass cache.
        let clean = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!clean.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);

        // Clean repeat hits cache.
        let clean_hit = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(clean_hit.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);

        // Setting ambient sub-ms REWIND_CLOCK_EPOCH_NS + preset + sleep scale must bypass pass cache,
        // execute with sub-ms precision preserved, resolve fields into RunRecord, and pick a distinct run ID.
        std::env::set_var("REWIND_CLOCK_EPOCH_NS", "1750000000123456");
        std::env::set_var("REWIND_CLOCK_EPOCH_PRESET", "y2038");
        std::env::set_var("REWIND_SLEEP_SCALE", "0x");
        assert_ne!(base_run_id_for_req(&req), clean.record.run_id);

        let amb1 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!amb1.cache_hit, "ambient override must bypass pass cache");
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
        assert_ne!(amb1.record.run_id, clean.record.run_id);
        assert_eq!(amb1.record.perturbations.clock_epoch_ms, Some(1_750_000_000));
        assert_eq!(amb1.record.perturbations.clock_epoch, Some(ClockEpoch::Y2038));
        assert_eq!(amb1.record.perturbations.sleep_scale_factor.as_deref(), Some("0x"));
        let amb_txt = fs::read_to_string(store.root().join(&amb1.record.run_id).join("ambient.txt")).unwrap();
        assert!(amb_txt.contains("NS=1750000000123456"), "{amb_txt}");
        assert!(amb_txt.contains("PRESET=y2038"), "{amb_txt}");
        assert!(amb_txt.contains("SCALE=0x"), "{amb_txt}");

        // Second execution under ambient overrides must also NOT hit cache.
        let amb2 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!amb2.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 3);

        // When scrub_env is active, ambient REWIND_* vars are cleared before worker exec.
        let mut scrub_req = req.clone();
        scrub_req.perturbations.scrub_env = true;
        assert!(ambient_execution_override_entries(&scrub_req).is_empty());
        let scrub_out = execute_single_run_detailed(&store, &adapter, &scrub_req).unwrap();
        assert!(!scrub_out.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 4);
        assert!(scrub_out.record.perturbations.clock_epoch_ms.is_none());
        let scrub_txt =
            fs::read_to_string(store.root().join(&scrub_out.record.run_id).join("ambient.txt")).unwrap();
        assert!(scrub_txt.contains("NS=\n"), "{scrub_txt}");
    }

    #[test]
    fn launch_policy_persists_empty_home_and_path_after_worker_config_deletion() {
        let _no_cache_guard = lock_clear_no_cache();
        struct InnerAdapter;
        impl WorkerAdapter for InnerAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
run_dir="$1"
printf '%s\n' '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
printf '%s\n' "HOME=${HOME-UNSET}|PATH=${PATH-UNSET}" > "$run_dir/env_seen.txt"
printf '%s\n' '{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"empty home"}}' > "$run_dir/.worker_result.json"
exit 1
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        "_".to_string(),
                        run_dir.to_string_lossy().into_owned(),
                    ],
                    env: vec![("PATH".to_string(), "/usr/bin:/bin".to_string())],
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let req = test_req(RunMode::Check, 5);
        let adapter = LaunchPolicyAdapter::empty_home_path(Box::new(InnerAdapter), true, true);
        let rec = execute_single_run(&store, &adapter, &req).unwrap();
        let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();

        assert!(!run_dir.join(".worker_config.json").exists());
        assert!(run_dir.join(LAUNCH_POLICY_FILENAME).is_file());
        let seen = fs::read_to_string(run_dir.join("env_seen.txt")).unwrap();
        assert_eq!(seen.trim(), "HOME=|PATH=");

        let loaded = load_recorded_launch_policy(&rec, Some(&run_dir));
        assert!(loaded.empty_home);
        assert!(loaded.empty_path);
        assert!(loaded.no_warm_pool);
        assert_ne!(base_run_id_for_req(&req), rec.run_id);
    }

    #[test]
    fn base_run_id_for_req_distinguishes_clock_epoch_ms() {
        let mut r1 = test_req(RunMode::Check, 9);
        let mut r2 = r1.clone();
        r2.perturbations.clock_epoch_ms = Some(1_750_000_000_000);
        let mut r3 = r1.clone();
        r3.perturbations.clock_epoch_ms = Some(1_750_000_000_001);
        assert_ne!(base_run_id_for_req(&r1), base_run_id_for_req(&r2));
        assert_ne!(base_run_id_for_req(&r2), base_run_id_for_req(&r3));
        r1.perturbations.clock_epoch_ms = Some(1_750_000_000_000);
        assert_eq!(base_run_id_for_req(&r1), base_run_id_for_req(&r2));
    }

    #[test]
    fn port_range_allocator_waits_without_issuing_overlapping_live_leases() {
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        // Range 65408..=65535 with size 64 has exactly 2 blocks: 65408..=65471 and 65472..=65535.
        let alloc = Arc::new(PortRangeAllocator::new(Some(65_408), Some(64)).unwrap());
        assert_eq!(alloc.num_blocks(), 2);

        let l0 = alloc.acquire();
        let l1 = alloc.acquire();
        assert_ne!(l0.range(), l1.range());

        let acquired_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiter_started = Arc::new(Barrier::new(2));
        let alloc_clone = Arc::clone(&alloc);
        let flag_clone = Arc::clone(&acquired_flag);
        let barrier_clone = Arc::clone(&waiter_started);
        let handle = std::thread::spawn(move || {
            barrier_clone.wait();
            let l2 = alloc_clone.acquire();
            flag_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            l2.range()
        });

        waiter_started.wait();
        std::thread::sleep(Duration::from_millis(40));
        assert!(
            !acquired_flag.load(std::sync::atomic::Ordering::SeqCst),
            "allocator must wait instead of issuing an overlapping third live lease"
        );

        let released_range = l0.range();
        drop(l0);
        let l2_range = handle.join().unwrap();
        assert_eq!(l2_range, released_range);
        assert_ne!(l2_range, l1.range());
    }

    #[test]
    fn port_isolated_requests_bypass_pass_cache_and_batch_limits_concurrency_to_blocks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _no_cache_guard = lock_clear_no_cache();

        // Test actual concurrent worker overlap by polling a lockfile in script.
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let active_dir = dir.path().join("active_ports");
        fs::create_dir_all(&active_dir).unwrap();

        struct OverlapCheckAdapter {
            calls: AtomicUsize,
            active_dir: PathBuf,
        }
        impl WorkerAdapter for OverlapCheckAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
tag="${{REWIND_PORT_RANGE_START}}-${{REWIND_PORT_RANGE_END}}"
marker="{active}/$tag"
if ! mkdir "$marker" 2>/dev/null; then
  echo "OVERLAPPING LIVE PORT RANGE: $tag" >&2
  exit 9
fi
sleep 0.04
rmdir "$marker"
echo '{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}' > "$run_dir/events.jsonl"
echo '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}}' > "$run_dir/.worker_result.json"
"#,
                    active = self.active_dir.display()
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let adapter = OverlapCheckAdapter {
            calls: AtomicUsize::new(0),
            active_dir,
        };
        let mut req = test_req(RunMode::Check, 0);
        req.port_isolation = true;
        // Exactly 2 blocks (65408..=65471, 65472..=65535), while requesting jobs=6.
        req.port_range_base = Some(65_408);
        req.port_range_size = Some(64);
        req.no_cache = false;

        // First: execute_single_run_detailed twice with no_cache=false must NOT reuse pass cache.
        let r1 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        let r2 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!r1.cache_hit);
        assert!(!r2.cache_hit, "port-isolated request must bypass pass cache");
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);

        // Second: batch with 6 seeds and jobs=6 on 2 blocks never overlaps live port blocks.
        let batch = execute_check_batch(&store, &adapter, &req, 6, Some(6), 6).unwrap();
        assert_eq!(batch.records.len(), 6);
        for rec in &batch.records {
            assert_eq!(rec.status, RunStatus::Pass, "overlap failure: {:?}", rec.failure);
        }

        // Third: single-block allocator retries bind collision without deadlocking.
        struct SingleBlockCollideOnce {
            calls: AtomicUsize,
        }
        impl WorkerAdapter for SingleBlockCollideOnce {
            fn build_command(&self, _: &RunRequest, _: &Path, _: &Path) -> Result<WorkerCommand> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let script = if n == 0 {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
echo '{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"bind_collision","message":"Address already in use","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
exit 1
"#
                } else {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
"#
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let dir_single = tempdir().unwrap();
        let store_single = RunStore::new(dir_single.path().join("runs"));
        let single_adapter = SingleBlockCollideOnce {
            calls: AtomicUsize::new(0),
        };
        let mut single_req = test_req(RunMode::Check, 0);
        single_req.port_isolation = true;
        single_req.port_range_base = Some(65_472); // 1 block: 65472..=65535
        single_req.port_range_size = Some(64);
        let single_batch =
            execute_check_batch(&store_single, &single_adapter, &single_req, 1, Some(4), 1).unwrap();
        assert_eq!(single_adapter.calls.load(Ordering::SeqCst), 2);
        assert_eq!(single_batch.records[0].status, RunStatus::Pass);
    }

    #[test]
    fn launch_policy_persists_full_effective_fields_after_worker_config_deletion() {
        let _no_cache_guard = lock_clear_no_cache();
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = CachePolicyAdapter::new(&[]);

        let mut req = test_req(RunMode::Check, 11);
        req.target_kind = "junit".to_string();
        req.preempt_on = "sync".to_string();
        req.unmanaged_block_ms = 4321;
        req.conflict_sites = vec!["App.java:12".to_string()];
        req.pct_horizon = Some(99);
        req.first_concurrent_step = Some(4);
        req.last_concurrent_step = Some(18);
        req.perturbations.clock_epoch_ms = Some(1_750_000_000_500);
        req.port_isolation = true;
        req.port_range_base = Some(28_000);
        req.port_range_size = Some(32);
        req.no_warm_pool = true;

        let out = execute_single_run_with_options(
            &store,
            &adapter,
            &req,
            Some(PortRange {
                start: 28_064,
                end: 28_095,
            }),
            false,
        )
        .unwrap();
        let (_, run_dir) = store.resolve_run(&out.record.run_id).unwrap();
        assert!(!run_dir.join(".worker_config.json").exists());
        assert!(run_dir.join(LAUNCH_POLICY_FILENAME).is_file());

        let loaded = load_recorded_launch_policy(&out.record, Some(&run_dir));
        assert_eq!(loaded.target_kind.as_deref(), Some("junit"));
        assert_eq!(loaded.preempt_on.as_deref(), Some("sync"));
        assert_eq!(loaded.unmanaged_block_ms, Some(4321));
        assert_eq!(loaded.conflict_sites, vec!["App.java:12".to_string()]);
        assert_eq!(loaded.pct_horizon, Some(99));
        assert_eq!(loaded.first_concurrent_step, Some(4));
        assert_eq!(loaded.last_concurrent_step, Some(18));
        assert_eq!(loaded.clock_epoch_ms, Some(1_750_000_000_500));
        assert!(loaded.port_isolation);
        assert_eq!(loaded.port_range_base, Some(28_064));
        assert_eq!(loaded.port_range_size, Some(32));
        assert!(loaded.no_warm_pool);
    }

    #[test]
    fn pass_cache_depends_on_inherited_env_when_unscrubbed_and_ignores_nonessential_when_scrubbed() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _no_cache_guard = lock_clear_no_cache();

        struct EnvVarGuard<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for EnvVarGuard<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let keys = ["REWIND_M04_ORDINARY_FLAG", "LD_LIBRARY_PATH"];
        let _restore = EnvVarGuard {
            saved: keys.iter().map(|&k| (k, std::env::var_os(k))).collect(),
        };
        std::env::set_var("REWIND_M04_ORDINARY_FLAG", "v1");
        std::env::set_var("LD_LIBRARY_PATH", "/lib/v1");

        struct CaptureVarAdapter {
            calls: AtomicUsize,
        }
        impl WorkerAdapter for CaptureVarAdapter {
            fn build_command(&self, _: &RunRequest, _: &Path, _: &Path) -> Result<WorkerCommand> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
printf '%s' "${REWIND_M04_ORDINARY_FLAG:-__UNSET__}" > "$run_dir/seen.txt"
printf '%s\n' '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
printf 'RWSCHED' > "$run_dir/schedule.bin"
printf '%s\n' '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}' > "$run_dir/.worker_result.json"
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = CaptureVarAdapter {
            calls: AtomicUsize::new(0),
        };
        let mut req = test_req(RunMode::Check, 5);
        req.no_cache = false;

        let r1 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!r1.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fs::read_to_string(store.root().join(&r1.record.run_id).join("seen.txt")).unwrap(),
            "v1"
        );

        let r1_hit = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(r1_hit.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);

        // Changing an ordinary inherited env var invalidates cache when scrub_env=false.
        std::env::set_var("REWIND_M04_ORDINARY_FLAG", "v2");
        let r2 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!r2.cache_hit, "changing inherited env var must invalidate pass cache");
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            fs::read_to_string(store.root().join(&r2.record.run_id).join("seen.txt")).unwrap(),
            "v2"
        );

        // Under scrub_env=true, non-essential inherited env var changes do NOT invalidate cache.
        req.perturbations.scrub_env = true;
        let s1 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!s1.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 3);

        std::env::set_var("REWIND_M04_ORDINARY_FLAG", "v3");
        let s1_hit = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(s1_hit.cache_hit, "scrub_env must ignore non-preserved env changes in cache key");
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 3);

        // Preserved env var (LD_LIBRARY_PATH) still invalidates cache even with scrub_env=true.
        std::env::set_var("LD_LIBRARY_PATH", "/lib/v2");
        let s2 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!s2.cache_hit, "preserved env var change must invalidate scrubbed cache key");
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn execute_single_run_expands_rewind_argfile_to_durable_cp_in_run_and_cache() {
        let _no_cache_guard = lock_clear_no_cache();

        struct ArgfileAdapter {
            cp: String,
        }
        impl WorkerAdapter for ArgfileAdapter {
            fn build_command(
                &self,
                _: &RunRequest,
                run_dir: &Path,
                _: &Path,
            ) -> Result<WorkerCommand> {
                let argfile = run_dir.join("rewind-999-1-abcd000011112222.args");
                let escaped = self
                    .cp
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n")
                    .replace('\r', "\\r");
                fs::write(&argfile, format!("-cp \"{escaped}\"\n")).unwrap();
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script,
                        format!("@{}", argfile.display()),
                        "dev.rewind.agent.RewindRunner".to_string(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let cp = "/opt/libs/a.jar:/opt/libs/with space \"quoted\".jar".to_string();
        let adapter = ArgfileAdapter { cp: cp.clone() };
        let mut req = test_req(RunMode::Check, 1);
        req.no_cache = false;

        let out = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!out.cache_hit);
        assert!(
            out.record.command.windows(2).any(|w| w == ["-cp", cp.as_str()]),
            "expected durable -cp <cp> in run record command: {:?}",
            out.record.command
        );
        assert!(
            out.record.command.iter().all(|a| !is_rewind_argfile_token(a)),
            "ephemeral @rewind-*.args must not be persisted: {:?}",
            out.record.command
        );

        // Delete the source run dir (removing the `.args` file) and confirm cache hit still carries durable `-cp`.
        let _ = store.delete_run(&out.record.run_id);
        let hit = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(hit.cache_hit);
        assert!(
            hit.record.command.windows(2).any(|w| w == ["-cp", cp.as_str()]),
            "expected durable -cp <cp> on cache hit: {:?}",
            hit.record.command
        );
        assert!(hit.record.command.iter().all(|a| !is_rewind_argfile_token(a)));
    }

    #[test]
    fn execute_single_run_bypasses_result_cache_when_inputs_hash_is_uncacheable() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _no_cache_guard = lock_clear_no_cache();

        struct CountingAdapter {
            calls: AtomicUsize,
        }
        impl WorkerAdapter for CountingAdapter {
            fn build_command(
                &self,
                _: &RunRequest,
                _: &Path,
                _: &Path,
            ) -> Result<WorkerCommand> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = CountingAdapter {
            calls: AtomicUsize::new(0),
        };
        let mut req = test_req(RunMode::Check, 1);
        req.no_cache = false;
        req.inputs_hash = format!("{}sha256:broken_link", crate::hash::UNCACHEABLE_INPUTS_HASH_PREFIX);

        let r1 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        let r2 = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!r1.cache_hit);
        assert!(!r2.cache_hit);
        assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn o_rust_06_external_python_target_edit_invalidates_pass_cache_key() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _no_cache_guard = lock_clear_no_cache();

        struct CountingAdapter(AtomicUsize);
        impl WorkerAdapter for CountingAdapter {
            fn build_command(
                &self,
                _: &RunRequest,
                _: &Path,
                _: &Path,
            ) -> Result<WorkerCommand> {
                self.0.fetch_add(1, Ordering::SeqCst);
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let ext = dir.path().join("ext");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&ext).unwrap();
        fs::write(proj.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        let ext_script = ext.join("external_script.py");
        fs::write(&ext_script, "print('v1')\n").unwrap();

        let store = RunStore::new(dir.path().join("runs"));
        let adapter = CountingAdapter(AtomicUsize::new(0));
        let mut req = test_req(RunMode::Check, 1);
        req.runtime = RuntimeKind::Python;
        req.runtime_version = "3.12.0".to_string();
        req.target = ext_script.to_string_lossy().into_owned();
        req.no_cache = false;
        req.inputs_hash = crate::hash::hash_python_inputs_with_workspace(
            &proj,
            &[],
            &req.runtime_version,
            &req.target,
            req.max_steps,
            req.timeout_virtual_ns,
            &[],
            req.virtual_cpus,
            &req.timezone,
            &req.locale,
            &req.perturbations,
        )
        .unwrap();

        let first = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!first.cache_hit);
        let hit = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(hit.cache_hit);

        fs::write(&ext_script, "print('v2')\n").unwrap();
        req.inputs_hash = crate::hash::hash_python_inputs_with_workspace(
            &proj,
            &[],
            &req.runtime_version,
            &req.target,
            req.max_steps,
            req.timeout_virtual_ns,
            &[],
            req.virtual_cpus,
            &req.timezone,
            &req.locale,
            &req.perturbations,
        )
        .unwrap();
        let after_edit = execute_single_run_detailed(&store, &adapter, &req).unwrap();
        assert!(!after_edit.cache_hit);
        assert_eq!(adapter.0.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn q_rust_02_non_rewind_argfile_invalidates_fingerprint_and_uncacheable_bypasses_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _no_cache_guard = lock_clear_no_cache();

        assert_eq!(non_rewind_argfile_path("@"), None);
        assert_eq!(non_rewind_argfile_path("-Xmx256m"), None);
        assert_eq!(
            non_rewind_argfile_path("@options.args"),
            Some(Path::new("options.args"))
        );

        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let classes = proj.join("classes");
        let agent = dir.path().join("agent.jar");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("App.class"), b"\xCA\xFE\xBA\xBE").unwrap();
        let argfile = proj.join("options.args");
        fs::write(&argfile, "-Xmx256m\n").unwrap();

        // Only actual readable `-cp "..."\n` Rewind argfiles are excluded by `non_rewind_argfile_path`.
        let missing_rewind = dir.path().join("rewind-123-0-abcd000011112222.args");
        assert_eq!(
            non_rewind_argfile_path(&format!("@{}", missing_rewind.display())),
            Some(missing_rewind.as_path())
        );
        let real_rewind = dir.path().join("rewind-123-0-0000111122223333.args");
        fs::write(&real_rewind, "-cp \"/opt/a.jar:/opt/b.jar\"\n").unwrap();
        assert_eq!(
            non_rewind_argfile_path(&format!("@{}", real_rewind.display())),
            None
        );

        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec!["@options.args".to_string(), "dev.rewind.agent.RewindRunner".to_string()],
            env: Vec::new(),
            cwd: Some(proj.clone()),
        };
        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        fs::write(&argfile, "-Xmx512m\n").unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(
            fp1, fp2,
            "mutating non-rewind @argfile contents must change worker_command_fingerprint"
        );

        struct ArgAdapter(AtomicUsize, PathBuf);
        impl WorkerAdapter for ArgAdapter {
            fn build_command(
                &self,
                _: &RunRequest,
                _: &Path,
                _: &Path,
            ) -> Result<WorkerCommand> {
                self.0.fetch_add(1, Ordering::SeqCst);
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script, format!("@{}", self.1.display())],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let store = RunStore::new(dir.path().join("runs"));
        let adapter = ArgAdapter(AtomicUsize::new(0), argfile.clone());
        let mut req = test_req(RunMode::Check, 1);
        req.runtime = RuntimeKind::Jvm;
        req.runtime_version = "21.0.5".to_string();
        req.no_cache = false;

        // With readable @argfile: caches and invalidates on edit.
        req.inputs_hash = crate::hash::hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&classes),
            &req.runtime_version,
            &req.target,
            req.max_steps,
            req.timeout_virtual_ns,
            &[format!("@{}", argfile.display())],
            req.virtual_cpus,
            &req.timezone,
            &req.locale,
            &req.perturbations,
        )
        .unwrap();
        assert!(!crate::hash::is_uncacheable_inputs_hash(&req.inputs_hash));
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert!(execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);

        fs::write(&argfile, "-Xmx1g\n").unwrap();
        req.inputs_hash = crate::hash::hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&classes),
            &req.runtime_version,
            &req.target,
            req.max_steps,
            req.timeout_virtual_ns,
            &[format!("@{}", argfile.display())],
            req.virtual_cpus,
            &req.timezone,
            &req.locale,
            &req.perturbations,
        )
        .unwrap();
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert_eq!(adapter.0.load(Ordering::SeqCst), 2);

        // Missing @argfile marks inputs_hash uncacheable and bypasses ResultCache.
        fs::remove_file(&argfile).unwrap();
        req.inputs_hash = crate::hash::hash_jvm_inputs_with_config(
            &agent,
            std::slice::from_ref(&classes),
            &req.runtime_version,
            &req.target,
            req.max_steps,
            req.timeout_virtual_ns,
            &[format!("@{}", argfile.display())],
            req.virtual_cpus,
            &req.timezone,
            &req.locale,
            &req.perturbations,
        )
        .unwrap();
        assert!(crate::hash::is_uncacheable_inputs_hash(&req.inputs_hash));
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert_eq!(adapter.0.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn r_rust_01_user_rewind_named_argfile_hashed_in_fingerprint_and_inputs_hash() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _no_cache_guard = lock_clear_no_cache();

        let dir = tempdir().unwrap();
        let proj = dir.path().join("proj");
        let classes = proj.join("classes");
        let agent = dir.path().join("agent.jar");
        fs::create_dir_all(&classes).unwrap();
        fs::write(&agent, b"PK\x03\x04agent").unwrap();
        fs::write(classes.join("App.class"), b"\xCA\xFE\xBA\xBE").unwrap();

        // User-supplied argfile whose basename happens to match `rewind-*.args`.
        let custom_argfile = proj.join("rewind-custom.args");
        fs::write(&custom_argfile, "-Xmx256m\n").unwrap();
        let custom_abs_tok = format!("@{}", custom_argfile.display());
        assert_eq!(
            non_rewind_argfile_path(&custom_abs_tok),
            Some(custom_argfile.as_path())
        );
        assert_eq!(parse_rewind_cp_argfile_token(&custom_abs_tok), None);

        // Multi-option line starting with `-cp "` and ending with `"\n` must NOT parse as an internal cp argfile.
        let multi_argfile = proj.join("rewind-multi.args");
        fs::write(&multi_argfile, "-cp \"a.jar\" -Dfoo=\"bar\"\n").unwrap();
        let multi_abs_tok = format!("@{}", multi_argfile.display());
        assert_eq!(parse_rewind_cp_argfile_token(&multi_abs_tok), None);
        assert_eq!(
            non_rewind_argfile_path(&multi_abs_tok),
            Some(multi_argfile.as_path())
        );

        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                "@rewind-custom.args".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(proj.clone()),
        };
        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        fs::write(&custom_argfile, "-Xmx512m\n").unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(
            fp1, fp2,
            "mutating @rewind-custom.args must invalidate worker_command_fingerprint"
        );

        let mut req = test_req(RunMode::Check, 1);
        req.runtime = RuntimeKind::Jvm;
        req.runtime_version = "21.0.5".to_string();
        req.no_cache = false;

        let hash_for = |arg_tok: &str| {
            crate::hash::hash_jvm_inputs_with_config(
                &agent,
                std::slice::from_ref(&classes),
                &req.runtime_version,
                &req.target,
                req.max_steps,
                req.timeout_virtual_ns,
                &[arg_tok.to_string()],
                req.virtual_cpus,
                &req.timezone,
                &req.locale,
                &req.perturbations,
            )
            .unwrap()
        };

        let ih1 = hash_for(&custom_abs_tok);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&ih1));
        fs::write(&custom_argfile, "-Xmx1g\n").unwrap();
        let ih2 = hash_for(&custom_abs_tok);
        assert_ne!(
            ih1, ih2,
            "mutating @rewind-custom.args must invalidate hash_jvm_inputs_with_config"
        );

        // Missing @rewind-missing.args must mark inputs_hash uncacheable and bypass ResultCache.
        let missing_tok = format!("@{}", proj.join("rewind-missing.args").display());
        req.inputs_hash = hash_for(&missing_tok);
        assert!(crate::hash::is_uncacheable_inputs_hash(&req.inputs_hash));

        struct SimpleAdapter(AtomicUsize, String);
        impl WorkerAdapter for SimpleAdapter {
            fn build_command(
                &self,
                _: &RunRequest,
                _: &Path,
                _: &Path,
            ) -> Result<WorkerCommand> {
                self.0.fetch_add(1, Ordering::SeqCst);
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script, self.1.clone()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = SimpleAdapter(AtomicUsize::new(0), missing_tok);
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert_eq!(adapter.0.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn r_rust_02_uncacheable_launch_fingerprint_bypasses_result_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _no_cache_guard = lock_clear_no_cache();

        struct UncacheableLaunchAdapter(AtomicUsize);
        impl WorkerAdapter for UncacheableLaunchAdapter {
            fn build_command(
                &self,
                _: &RunRequest,
                _: &Path,
                _: &Path,
            ) -> Result<WorkerCommand> {
                self.0.fetch_add(1, Ordering::SeqCst);
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }

            fn launch_fingerprint(&self, _req: &RunRequest) -> String {
                format!(
                    "{}sha256:broken_pythonpath",
                    crate::hash::UNCACHEABLE_INPUTS_HASH_PREFIX
                )
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = UncacheableLaunchAdapter(AtomicUsize::new(0));
        let wrapped = LaunchPolicyAdapter::empty_home_path(Box::new(UncacheableLaunchAdapter(AtomicUsize::new(0))), true, false);
        let mut req = test_req(RunMode::Check, 1);
        req.no_cache = false;
        assert!(!crate::hash::is_uncacheable_inputs_hash(&req.inputs_hash));
        assert!(crate::hash::is_uncacheable_inputs_hash(
            &wrapped.launch_fingerprint(&req)
        ));

        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert_eq!(adapter.0.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn s_rust_02_worker_command_fingerprint_hashes_javaagent_jar_and_marks_missing_uncacheable() {
        assert_eq!(javaagent_jar_path("-Xmx256m"), None);
        assert_eq!(javaagent_jar_path("-javaagent:"), None);
        assert_eq!(javaagent_jar_path("-javaagent:=opts"), None);
        assert_eq!(
            javaagent_jar_path("-javaagent:agents/custom.jar=mode=fast,k=v/1"),
            Some(Path::new("agents/custom.jar"))
        );

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("sub");
        let jar = work_dir.join("agents/custom.jar");
        fs::create_dir_all(jar.parent().unwrap()).unwrap();
        fs::write(&jar, b"PK\x03\x04agent-v1").unwrap();

        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                "-javaagent:agents/custom.jar=mode=fast".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir.clone()),
        };

        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&jar, b"PK\x03\x04agent-v2").unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp2));
        assert_ne!(
            fp1, fp2,
            "mutating relative -javaagent JAR resolved against cmd.cwd must change fingerprint"
        );

        fs::remove_file(&jar).unwrap();
        let fp_missing = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(crate::hash::is_uncacheable_inputs_hash(&fp_missing));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&jar, b"PK\x03\x04agent-locked").unwrap();
            fs::set_permissions(&jar, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&jar).is_err() {
                let fp_unreadable = worker_command_fingerprint(&cmd, &["jvm"]);
                assert!(crate::hash::is_uncacheable_inputs_hash(&fp_unreadable));
            }
            let _ = fs::set_permissions(&jar, fs::Permissions::from_mode(0o644));
        }
    }

    #[test]
    fn t_rust_01_worker_command_fingerprint_hashes_class_summary_file_and_marks_missing_uncacheable() {
        assert_eq!(class_summary_file_path("-Xmx256m"), None);
        assert_eq!(class_summary_file_path("-Drewind.classSummaryFile="), None);
        assert_eq!(class_summary_file_path("-Drewind.classSummaryFile=   "), None);
        assert_eq!(
            class_summary_file_path("-Drewind.classSummaryFile=summaries/app.bin"),
            Some(Path::new("summaries/app.bin"))
        );

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("sub");
        let summary = work_dir.join("summaries/app.bin");
        fs::create_dir_all(summary.parent().unwrap()).unwrap();
        fs::write(&summary, b"SUMMARY-V1").unwrap();

        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                "-Drewind.classSummaryFile=summaries/app.bin".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir.clone()),
        };

        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&summary, b"SUMMARY-V2").unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp2));
        assert_ne!(
            fp1, fp2,
            "mutating relative -Drewind.classSummaryFile resolved against cmd.cwd must change fingerprint"
        );

        // Also covers REWIND_CLASS_SUMMARY_FILE via cmd.env when no -D property is present.
        let env_cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec!["dev.rewind.agent.RewindRunner".to_string()],
            env: vec![(
                "REWIND_CLASS_SUMMARY_FILE".to_string(),
                "summaries/app.bin".to_string(),
            )],
            cwd: Some(work_dir.clone()),
        };
        let env_fp1 = worker_command_fingerprint(&env_cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&env_fp1));
        fs::write(&summary, b"SUMMARY-V3").unwrap();
        let env_fp2 = worker_command_fingerprint(&env_cmd, &["jvm"]);
        assert_ne!(env_fp1, env_fp2);

        fs::remove_file(&summary).unwrap();
        let fp_missing = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(crate::hash::is_uncacheable_inputs_hash(&fp_missing));
        let env_fp_missing = worker_command_fingerprint(&env_cmd, &["jvm"]);
        assert!(crate::hash::is_uncacheable_inputs_hash(&env_fp_missing));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&summary, b"SUMMARY-LOCKED").unwrap();
            fs::set_permissions(&summary, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&summary).is_err() {
                let fp_unreadable = worker_command_fingerprint(&cmd, &["jvm"]);
                assert!(crate::hash::is_uncacheable_inputs_hash(&fp_unreadable));
            }
            let _ = fs::set_permissions(&summary, fs::Permissions::from_mode(0o644));
        }
    }

    #[test]
    fn u_rust_02_worker_command_fingerprint_hashes_xbootclasspath_files_and_dirs() {
        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("sub");
        let boot_dir = work_dir.join("boot/classes");
        let boot_jar = work_dir.join("boot/patch.jar");
        let boot_pre = work_dir.join("boot/prepend.jar");
        fs::create_dir_all(&boot_dir).unwrap();
        fs::write(&boot_jar, b"PK\x03\x04boot-v1").unwrap();
        fs::write(&boot_pre, b"PK\x03\x04pre-v1").unwrap();
        fs::write(boot_dir.join("Patch.class"), b"class-v1").unwrap();

        let joined_a = std::env::join_paths(["boot/patch.jar", "boot/classes"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                format!("-Xbootclasspath/a:{joined_a}"),
                "-Xbootclasspath/p:boot/prepend.jar".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir.clone()),
        };

        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&boot_jar, b"PK\x03\x04boot-v2").unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp1, fp2);

        fs::write(boot_dir.join("Patch.class"), b"class-v2").unwrap();
        let fp3 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp2, fp3);

        fs::write(&boot_pre, b"PK\x03\x04pre-v2").unwrap();
        let fp4 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp3, fp4);

        let missing_cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec!["-Xbootclasspath/a:boot/missing.jar".to_string()],
            env: Vec::new(),
            cwd: Some(work_dir),
        };
        assert!(crate::hash::is_uncacheable_inputs_hash(
            &worker_command_fingerprint(&missing_cmd, &["jvm"])
        ));
    }

    #[test]
    fn u_rust_03_worker_command_fingerprint_expands_argfiles_for_agents_bootclasspath_and_cycles() {
        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("sub");
        fs::create_dir_all(work_dir.join("agents")).unwrap();
        fs::create_dir_all(work_dir.join("boot")).unwrap();

        let java_agent = work_dir.join("agents/custom.jar");
        let native_agent = work_dir.join("agents/native.so");
        let boot_jar = work_dir.join("boot/extra.jar");
        fs::write(&java_agent, b"PK\x03\x04agent-v1").unwrap();
        fs::write(&native_agent, b"ELF-v1").unwrap();
        fs::write(&boot_jar, b"PK\x03\x04boot-v1").unwrap();

        let inner_args = work_dir.join("inner.args");
        fs::write(
            &inner_args,
            "-javaagent:agents/custom.jar=k=v\n-agentpath:agents/native.so=dbg\n-Xbootclasspath/a:boot/extra.jar\n",
        )
        .unwrap();
        let outer_args = work_dir.join("outer.args");
        fs::write(&outer_args, "@inner.args\n").unwrap();

        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                "@outer.args".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir.clone()),
        };

        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&java_agent, b"PK\x03\x04agent-v2").unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp1, fp2);

        fs::write(&native_agent, b"ELF-v2").unwrap();
        let fp3 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp2, fp3);

        fs::write(&boot_jar, b"PK\x03\x04boot-v2").unwrap();
        let fp4 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp3, fp4);

        // Missing referenced agent inside argfile marks uncacheable.
        fs::remove_file(&java_agent).unwrap();
        assert!(crate::hash::is_uncacheable_inputs_hash(
            &worker_command_fingerprint(&cmd, &["jvm"])
        ));

        // Cyclic @argfiles mark uncacheable cleanly without recursing forever.
        let cyc_a = work_dir.join("cyc_a.args");
        let cyc_b = work_dir.join("cyc_b.args");
        fs::write(&cyc_a, "@cyc_b.args\n").unwrap();
        fs::write(&cyc_b, "@cyc_a.args\n").unwrap();
        let cyc_cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec!["@cyc_a.args".to_string()],
            env: Vec::new(),
            cwd: Some(work_dir),
        };
        assert!(crate::hash::is_uncacheable_inputs_hash(
            &worker_command_fingerprint(&cyc_cmd, &["jvm"])
        ));
    }

    #[test]
    fn u_rust_04_jvm_env_options_invalidate_inherited_digest_and_result_cache_when_unscrubbed() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _no_cache_guard = lock_clear_no_cache();
        struct RestoreEnv<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for RestoreEnv<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _restore = RestoreEnv {
            saved: JVM_TOOL_OPTIONS_ENV_KEYS
                .iter()
                .map(|&k| (k, std::env::var_os(k)))
                .collect(),
        };
        for &k in JVM_TOOL_OPTIONS_ENV_KEYS {
            std::env::remove_var(k);
        }

        let dir = tempdir().unwrap();
        let tool_agent = dir.path().join("tool-agent.jar");
        let boot_jar = dir.path().join("env-boot.jar");
        let env_argfile = dir.path().join("jdk-env.args");
        let nested_agent = dir.path().join("nested-env-agent.jar");
        fs::write(&tool_agent, b"PK\x03\x04tool-v1").unwrap();
        fs::write(&boot_jar, b"PK\x03\x04boot-v1").unwrap();
        fs::write(&nested_agent, b"PK\x03\x04nested-v1").unwrap();
        fs::write(&env_argfile, format!("-javaagent:{}\n", nested_agent.display())).unwrap();

        std::env::set_var(
            "JAVA_TOOL_OPTIONS",
            format!("-javaagent:{}", tool_agent.display()),
        );
        std::env::set_var(
            "_JAVA_OPTIONS",
            format!("-Xbootclasspath/a:{}", boot_jar.display()),
        );
        std::env::set_var(
            "JDK_JAVA_OPTIONS",
            format!("@{}", env_argfile.display()),
        );

        let mut req = test_req(RunMode::Check, 1);
        req.runtime = RuntimeKind::Jvm;
        req.runtime_version = "21.0.5".to_string();
        req.no_cache = false;

        let d1 = effective_inherited_env_digest(&req);
        let (efp1, unc1) = jvm_env_options_fingerprint(&[], None, true);
        assert!(!unc1);
        assert!(!efp1.is_empty());

        // Mutating tool_agent referenced by JAVA_TOOL_OPTIONS changes both digests.
        fs::write(&tool_agent, b"PK\x03\x04tool-v2").unwrap();
        let d2 = effective_inherited_env_digest(&req);
        let (efp2, _) = jvm_env_options_fingerprint(&[], None, true);
        assert_ne!(d1, d2);
        assert_ne!(efp1, efp2);

        // Mutating boot_jar referenced by _JAVA_OPTIONS changes both digests.
        fs::write(&boot_jar, b"PK\x03\x04boot-v2").unwrap();
        let d3 = effective_inherited_env_digest(&req);
        let (efp3, _) = jvm_env_options_fingerprint(&[], None, true);
        assert_ne!(d2, d3);
        assert_ne!(efp2, efp3);

        // Mutating nested_agent referenced inside @argfile in JDK_JAVA_OPTIONS changes both digests.
        fs::write(&nested_agent, b"PK\x03\x04nested-v2").unwrap();
        let d4 = effective_inherited_env_digest(&req);
        let (efp4, _) = jvm_env_options_fingerprint(&[], None, true);
        assert_ne!(d3, d4);
        assert_ne!(efp3, efp4);

        // When scrub_env is active, inherited JAVA_TOOL_OPTIONS/_JAVA_OPTIONS/JDK_JAVA_OPTIONS are ignored.
        let mut scrub_req = req.clone();
        scrub_req.perturbations.scrub_env = true;
        let ds1 = effective_inherited_env_digest(&scrub_req);
        let (efp_scrub, unc_scrub) = jvm_env_options_fingerprint(&[], None, false);
        assert!(efp_scrub.is_empty());
        assert!(!unc_scrub);
        fs::write(&tool_agent, b"PK\x03\x04tool-v3").unwrap();
        assert_eq!(ds1, effective_inherited_env_digest(&scrub_req));

        // End-to-end ResultCache invalidation when JAVA_TOOL_OPTIONS agent changes bytes.
        struct SimpleJvmAdapter(AtomicUsize);
        impl WorkerAdapter for SimpleJvmAdapter {
            fn build_command(
                &self,
                _: &RunRequest,
                _: &Path,
                _: &Path,
            ) -> Result<WorkerCommand> {
                self.0.fetch_add(1, Ordering::SeqCst);
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = SimpleJvmAdapter(AtomicUsize::new(0));
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert!(execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        fs::write(&tool_agent, b"PK\x03\x04tool-v4").unwrap();
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert_eq!(adapter.0.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn v_rust_03_worker_command_fingerprint_tracks_module_path_and_java_tool_options() {
        let _no_cache_guard = lock_clear_no_cache();
        struct RestoreEnv<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for RestoreEnv<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _restore = RestoreEnv {
            saved: JVM_TOOL_OPTIONS_ENV_KEYS
                .iter()
                .map(|&k| (k, std::env::var_os(k)))
                .collect(),
        };
        for &k in JVM_TOOL_OPTIONS_ENV_KEYS {
            std::env::remove_var(k);
        }

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(work_dir.join("mods/exploded")).unwrap();
        fs::create_dir_all(work_dir.join("pmods")).unwrap();
        fs::create_dir_all(work_dir.join("up")).unwrap();
        fs::create_dir_all(work_dir.join("argmods")).unwrap();
        fs::create_dir_all(work_dir.join("envmods")).unwrap();

        let mod_jar = work_dir.join("mods/app.jar");
        let mod_cls = work_dir.join("mods/exploded/module-info.class");
        let p_jar = work_dir.join("pmods/p.jar");
        let up_jar = work_dir.join("up/u.jar");
        let arg_jar = work_dir.join("argmods/a.jar");
        let env_jar = work_dir.join("envmods/e.jar");
        fs::write(&mod_jar, b"PK\x03\x04mod-v1").unwrap();
        fs::write(&mod_cls, b"CLS-v1").unwrap();
        fs::write(&p_jar, b"PK\x03\x04p-v1").unwrap();
        fs::write(&up_jar, b"PK\x03\x04up-v1").unwrap();
        fs::write(&arg_jar, b"PK\x03\x04arg-v1").unwrap();
        fs::write(&env_jar, b"PK\x03\x04env-v1").unwrap();

        let argfile = work_dir.join("opts.args");
        fs::write(&argfile, "--module-path argmods/a.jar\n").unwrap();

        let mp_pair = std::env::join_paths(["mods/app.jar", "mods/exploded"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                format!("--module-path={mp_pair}"),
                "-p".to_string(),
                "pmods/p.jar".to_string(),
                "--upgrade-module-path".to_string(),
                "up/u.jar".to_string(),
                "@opts.args".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir.clone()),
        };

        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&mod_jar, b"PK\x03\x04mod-v2").unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp1, fp2);

        fs::write(&mod_cls, b"CLS-v2").unwrap();
        let fp3 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp2, fp3);

        fs::write(&p_jar, b"PK\x03\x04p-v2").unwrap();
        let fp4 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp3, fp4);

        fs::write(&up_jar, b"PK\x03\x04up-v2").unwrap();
        let fp5 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp4, fp5);

        fs::write(&arg_jar, b"PK\x03\x04arg-v2").unwrap();
        let fp6 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp5, fp6);

        // JAVA_TOOL_OPTIONS with `-p <val>` invalidates jvm_env_options_fingerprint & inherited digest.
        std::env::set_var("JAVA_TOOL_OPTIONS", format!("-p {}", env_jar.display()));
        let mut req = test_req(RunMode::Check, 1);
        req.runtime = RuntimeKind::Jvm;
        req.runtime_version = "21.0.5".to_string();
        req.no_cache = false;
        let d1 = effective_inherited_env_digest(&req);
        let (efp1, unc1) = jvm_env_options_fingerprint(&[], None, true);
        assert!(!unc1);
        fs::write(&env_jar, b"PK\x03\x04env-v2").unwrap();
        let d2 = effective_inherited_env_digest(&req);
        let (efp2, _) = jvm_env_options_fingerprint(&[], None, true);
        assert_ne!(d1, d2);
        assert_ne!(efp1, efp2);

        // Missing module-path target marks worker_command_fingerprint uncacheable.
        fs::remove_file(&p_jar).unwrap();
        assert!(crate::hash::is_uncacheable_inputs_hash(
            &worker_command_fingerprint(&cmd, &["jvm"])
        ));
    }

    fn build_stored_test_jar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data) in entries {
            let lfh_offset = u32::try_from(out.len()).unwrap();
            let crc = crate::artifact_diff::crc32_ieee(data);
            let name_bytes = name.as_bytes();
            let name_len = u16::try_from(name_bytes.len()).unwrap();
            let size = u32::try_from(data.len()).unwrap();

            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&name_len.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&lfh_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = u32::try_from(out.len()).unwrap();
        let cd_size = u32::try_from(cd.len()).unwrap();
        let count = u16::try_from(entries.len()).unwrap();
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn w_rust_01_worker_command_fingerprint_tracks_patch_module_and_java_tool_options() {
        let _no_cache_guard = lock_clear_no_cache();
        struct RestoreEnv<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for RestoreEnv<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _restore = RestoreEnv {
            saved: JVM_TOOL_OPTIONS_ENV_KEYS
                .iter()
                .map(|&k| (k, std::env::var_os(k)))
                .collect(),
        };
        for &k in JVM_TOOL_OPTIONS_ENV_KEYS {
            std::env::remove_var(k);
        }

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(work_dir.join("patches/dir/java/lang")).unwrap();

        let p1 = work_dir.join("patches/base.jar");
        let p_dir_cls = work_dir.join("patches/dir/java/lang/H.class");
        let p2 = work_dir.join("patches/sql.jar");
        let p3 = work_dir.join("patches/arg.jar");
        let env_p = work_dir.join("patches/env.jar");
        fs::write(&p1, b"PK\x03\x04p1-v1").unwrap();
        fs::write(&p_dir_cls, b"H-v1").unwrap();
        fs::write(&p2, b"PK\x03\x04p2-v1").unwrap();
        fs::write(&p3, b"PK\x03\x04p3-v1").unwrap();
        fs::write(&env_p, b"PK\x03\x04env-v1").unwrap();

        let argfile = work_dir.join("patch.args");
        fs::write(&argfile, "--patch-module java.xml=patches/arg.jar\n").unwrap();

        let pair = std::env::join_paths(["patches/base.jar", "patches/dir"])
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                format!("--patch-module=java.base={pair}"),
                "--patch-module".to_string(),
                "java.sql=patches/sql.jar".to_string(),
                "@patch.args".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir.clone()),
        };

        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&p1, b"PK\x03\x04p1-v2").unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp1, fp2);

        fs::write(&p_dir_cls, b"H-v2").unwrap();
        let fp3 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp2, fp3);

        fs::write(&p2, b"PK\x03\x04p2-v2").unwrap();
        let fp4 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp3, fp4);

        fs::write(&p3, b"PK\x03\x04p3-v2").unwrap();
        let fp5 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp4, fp5);

        std::env::set_var(
            "JAVA_TOOL_OPTIONS",
            format!("--patch-module=java.logging={}", env_p.display()),
        );
        let mut req = test_req(RunMode::Check, 1);
        req.runtime = RuntimeKind::Jvm;
        req.runtime_version = "21.0.5".to_string();
        req.no_cache = false;
        let d1 = effective_inherited_env_digest(&req);
        let (efp1, unc1) = jvm_env_options_fingerprint(&[], None, true);
        assert!(!unc1);
        fs::write(&env_p, b"PK\x03\x04env-v2").unwrap();
        let d2 = effective_inherited_env_digest(&req);
        let (efp2, _) = jvm_env_options_fingerprint(&[], None, true);
        assert_ne!(d1, d2);
        assert_ne!(efp1, efp2);

        fs::remove_file(&p2).unwrap();
        assert!(crate::hash::is_uncacheable_inputs_hash(
            &worker_command_fingerprint(&cmd, &["jvm"])
        ));
    }

    #[test]
    fn w_rust_02_worker_command_fingerprint_tracks_javaagent_manifest_class_path_and_java_tool_options(
    ) {
        let _no_cache_guard = lock_clear_no_cache();
        struct RestoreEnv<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for RestoreEnv<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _restore = RestoreEnv {
            saved: JVM_TOOL_OPTIONS_ENV_KEYS
                .iter()
                .map(|&k| (k, std::env::var_os(k)))
                .collect(),
        };
        for &k in JVM_TOOL_OPTIONS_ENV_KEYS {
            std::env::remove_var(k);
        }

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(work_dir.join("agents/libs")).unwrap();

        let top_agent = work_dir.join("agents/top.jar");
        let top_dep = work_dir.join("agents/libs/top-dep.jar");
        let top_trans = work_dir.join("agents/libs/top-trans.jar");
        let arg_agent = work_dir.join("agents/arg.jar");
        let arg_dep = work_dir.join("agents/libs/arg-dep.jar");
        let env_agent = work_dir.join("agents/env.jar");
        let env_dep = work_dir.join("agents/libs/env-dep.jar");

        fs::write(&top_trans, build_stored_test_jar(&[("T.class", b"t-v1")])).unwrap();
        fs::write(
            &top_dep,
            build_stored_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: top-trans.jar\r\n",
            )]),
        )
        .unwrap();
        fs::write(
            &top_agent,
            build_stored_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: libs/top-dep.jar\r\n",
            )]),
        )
        .unwrap();
        fs::write(&arg_dep, build_stored_test_jar(&[("A.class", b"a-v1")])).unwrap();
        fs::write(
            &arg_agent,
            build_stored_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: libs/arg-dep.jar\r\n",
            )]),
        )
        .unwrap();
        fs::write(&env_dep, build_stored_test_jar(&[("E.class", b"e-v1")])).unwrap();
        fs::write(
            &env_agent,
            build_stored_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nClass-Path: libs/env-dep.jar\r\n",
            )]),
        )
        .unwrap();

        let argfile = work_dir.join("agent.args");
        fs::write(&argfile, "-javaagent:agents/arg.jar=k=v\n").unwrap();

        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                "-javaagent:agents/top.jar=fast".to_string(),
                "@agent.args".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir.clone()),
        };

        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&top_trans, build_stored_test_jar(&[("T.class", b"t-v2")])).unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp1, fp2);

        fs::write(&arg_dep, build_stored_test_jar(&[("A.class", b"a-v2")])).unwrap();
        let fp3 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp2, fp3);

        std::env::set_var(
            "JAVA_TOOL_OPTIONS",
            format!("-javaagent:{}=opt", env_agent.display()),
        );
        let mut req = test_req(RunMode::Check, 1);
        req.runtime = RuntimeKind::Jvm;
        req.runtime_version = "21.0.5".to_string();
        req.no_cache = false;
        let d1 = effective_inherited_env_digest(&req);
        let (efp1, unc1) = jvm_env_options_fingerprint(&[], None, true);
        assert!(!unc1);

        fs::write(&env_dep, build_stored_test_jar(&[("E.class", b"e-v2")])).unwrap();
        let d2 = effective_inherited_env_digest(&req);
        let (efp2, _) = jvm_env_options_fingerprint(&[], None, true);
        assert_ne!(d1, d2);
        assert_ne!(efp1, efp2);

        // End-to-end ResultCache invalidation when JAVA_TOOL_OPTIONS agent Class-Path dep changes.
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct SimpleAgentAdapter(WorkerCommand, AtomicUsize);
        impl WorkerAdapter for SimpleAgentAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.1.fetch_add(1, Ordering::SeqCst);
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
            fn launch_fingerprint(&self, req: &RunRequest) -> String {
                let (efp, unc) = jvm_env_options_fingerprint(
                    &self.0.env,
                    self.0.cwd.as_deref(),
                    !req.perturbations.scrub_env,
                );
                let fp = worker_command_fingerprint(&self.0, &["jvm", &efp]);
                if unc && !crate::hash::is_uncacheable_inputs_hash(&fp) {
                    format!("{}{fp}", crate::hash::UNCACHEABLE_INPUTS_HASH_PREFIX)
                } else {
                    fp
                }
            }
        }
        let store = RunStore::new(dir.path().join("store"));
        let adapter = SimpleAgentAdapter(cmd.clone(), AtomicUsize::new(0));
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert!(execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        fs::write(&env_dep, build_stored_test_jar(&[("E.class", b"e-v3")])).unwrap();
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert_eq!(adapter.1.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn x_rust_01_worker_command_fingerprint_and_env_track_vm_options_file_and_cache() {
        let _no_cache_guard = lock_clear_no_cache();
        struct RestoreEnv<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for RestoreEnv<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _restore = RestoreEnv {
            saved: JVM_TOOL_OPTIONS_ENV_KEYS
                .iter()
                .map(|&k| (k, std::env::var_os(k)))
                .collect(),
        };
        for &k in JVM_TOOL_OPTIONS_ENV_KEYS {
            std::env::remove_var(k);
        }

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(work_dir.join("conf")).unwrap();
        fs::create_dir_all(work_dir.join("agents")).unwrap();

        let vm_opts = work_dir.join("conf/app.vmopts");
        let vm_agent = work_dir.join("agents/vm-agent.jar");
        let env_vm_opts = work_dir.join("conf/env.vmopts");
        let env_vm_agent = work_dir.join("agents/env-vm-agent.jar");
        fs::write(&vm_agent, build_stored_test_jar(&[("A.class", b"a-v1")])).unwrap();
        fs::write(&env_vm_agent, build_stored_test_jar(&[("E.class", b"e-v1")])).unwrap();
        fs::write(&vm_opts, "-Xmx128m\n-javaagent:agents/vm-agent.jar\n").unwrap();
        fs::write(
            &env_vm_opts,
            format!("-Xmx128m\n-javaagent:{}\n", env_vm_agent.display()),
        )
        .unwrap();

        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                "-XX:VMOptionsFile=conf/app.vmopts".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir.clone()),
        };

        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&vm_opts, "-Xmx256m\n-javaagent:agents/vm-agent.jar\n").unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp1, fp2);

        fs::write(&vm_agent, build_stored_test_jar(&[("A.class", b"a-v2")])).unwrap();
        let fp3 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp2, fp3);

        std::env::set_var(
            "JAVA_TOOL_OPTIONS",
            format!("-XX:VMOptionsFile={}", env_vm_opts.display()),
        );
        let mut req = test_req(RunMode::Check, 1);
        req.runtime = RuntimeKind::Jvm;
        req.runtime_version = "21.0.5".to_string();
        req.no_cache = false;

        let d1 = effective_inherited_env_digest(&req);
        let (efp1, unc1) = jvm_env_options_fingerprint(&[], None, true);
        assert!(!unc1);
        assert!(!efp1.is_empty());

        fs::write(
            &env_vm_opts,
            format!("-Xmx256m\n-javaagent:{}\n", env_vm_agent.display()),
        )
        .unwrap();
        let d2 = effective_inherited_env_digest(&req);
        let (efp2, _) = jvm_env_options_fingerprint(&[], None, true);
        assert_ne!(d1, d2);
        assert_ne!(efp1, efp2);

        fs::write(&env_vm_agent, build_stored_test_jar(&[("E.class", b"e-v2")])).unwrap();
        let d3 = effective_inherited_env_digest(&req);
        let (efp3, _) = jvm_env_options_fingerprint(&[], None, true);
        assert_ne!(d2, d3);
        assert_ne!(efp2, efp3);

        use std::sync::atomic::{AtomicUsize, Ordering};
        struct SimpleVmOptsAdapter(WorkerCommand, AtomicUsize);
        impl WorkerAdapter for SimpleVmOptsAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.1.fetch_add(1, Ordering::SeqCst);
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
            fn launch_fingerprint(&self, req: &RunRequest) -> String {
                let (efp, unc) = jvm_env_options_fingerprint(
                    &self.0.env,
                    self.0.cwd.as_deref(),
                    !req.perturbations.scrub_env,
                );
                let fp = worker_command_fingerprint(&self.0, &["jvm", &efp]);
                if unc && !crate::hash::is_uncacheable_inputs_hash(&fp) {
                    format!("{}{fp}", crate::hash::UNCACHEABLE_INPUTS_HASH_PREFIX)
                } else {
                    fp
                }
            }
        }
        let store = RunStore::new(dir.path().join("store"));
        let adapter = SimpleVmOptsAdapter(cmd, AtomicUsize::new(0));
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert!(execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        fs::write(&env_vm_agent, build_stored_test_jar(&[("E.class", b"e-v3")])).unwrap();
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert_eq!(adapter.1.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn x_rust_02_worker_command_fingerprint_and_env_track_javaagent_boot_class_path_and_cache() {
        let _no_cache_guard = lock_clear_no_cache();
        struct RestoreEnv<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for RestoreEnv<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _restore = RestoreEnv {
            saved: JVM_TOOL_OPTIONS_ENV_KEYS
                .iter()
                .map(|&k| (k, std::env::var_os(k)))
                .collect(),
        };
        for &k in JVM_TOOL_OPTIONS_ENV_KEYS {
            std::env::remove_var(k);
        }

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(work_dir.join("agents/boot")).unwrap();

        let top_agent = work_dir.join("agents/top.jar");
        let top_boot = work_dir.join("agents/boot/top-boot.jar");
        let env_agent = work_dir.join("agents/env.jar");
        let env_boot = work_dir.join("agents/boot/env-boot.jar");

        fs::write(&top_boot, build_stored_test_jar(&[("TB.class", b"tb-v1")])).unwrap();
        fs::write(
            &top_agent,
            build_stored_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nBoot-Class-Path: boot/top-boot.jar\r\n",
            )]),
        )
        .unwrap();
        fs::write(&env_boot, build_stored_test_jar(&[("EB.class", b"eb-v1")])).unwrap();
        fs::write(
            &env_agent,
            build_stored_test_jar(&[(
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nBoot-Class-Path: boot/env-boot.jar\r\n",
            )]),
        )
        .unwrap();

        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                "-javaagent:agents/top.jar=fast".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir),
        };

        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp1));

        fs::write(&top_boot, build_stored_test_jar(&[("TB.class", b"tb-v2")])).unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp1, fp2);

        std::env::set_var(
            "JAVA_TOOL_OPTIONS",
            format!("-javaagent:{}=opt", env_agent.display()),
        );
        let mut req = test_req(RunMode::Check, 1);
        req.runtime = RuntimeKind::Jvm;
        req.runtime_version = "21.0.5".to_string();
        req.no_cache = false;

        let d1 = effective_inherited_env_digest(&req);
        let (efp1, unc1) = jvm_env_options_fingerprint(&[], None, true);
        assert!(!unc1);

        fs::write(&env_boot, build_stored_test_jar(&[("EB.class", b"eb-v2")])).unwrap();
        let d2 = effective_inherited_env_digest(&req);
        let (efp2, _) = jvm_env_options_fingerprint(&[], None, true);
        assert_ne!(d1, d2);
        assert_ne!(efp1, efp2);

        use std::sync::atomic::{AtomicUsize, Ordering};
        struct SimpleBootAdapter(WorkerCommand, AtomicUsize);
        impl WorkerAdapter for SimpleBootAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.1.fetch_add(1, Ordering::SeqCst);
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
            fn launch_fingerprint(&self, req: &RunRequest) -> String {
                let (efp, unc) = jvm_env_options_fingerprint(
                    &self.0.env,
                    self.0.cwd.as_deref(),
                    !req.perturbations.scrub_env,
                );
                let fp = worker_command_fingerprint(&self.0, &["jvm", &efp]);
                if unc && !crate::hash::is_uncacheable_inputs_hash(&fp) {
                    format!("{}{fp}", crate::hash::UNCACHEABLE_INPUTS_HASH_PREFIX)
                } else {
                    fp
                }
            }
        }
        let store = RunStore::new(dir.path().join("store"));
        let adapter = SimpleBootAdapter(cmd, AtomicUsize::new(0));
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert!(execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        fs::write(&env_boot, build_stored_test_jar(&[("EB.class", b"eb-v3")])).unwrap();
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert_eq!(adapter.1.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn y_rust_03_worker_command_fingerprint_and_env_track_xx_flags_file_and_cache() {
        let _no_cache_guard = lock_clear_no_cache();
        struct RestoreEnv<'a> {
            saved: Vec<(&'a str, Option<std::ffi::OsString>)>,
        }
        impl Drop for RestoreEnv<'_> {
            fn drop(&mut self) {
                for (k, v) in self.saved.drain(..) {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
        let _restore = RestoreEnv {
            saved: JVM_TOOL_OPTIONS_ENV_KEYS
                .iter()
                .map(|&k| (k, std::env::var_os(k)))
                .collect(),
        };
        for &k in JVM_TOOL_OPTIONS_ENV_KEYS {
            std::env::remove_var(k);
        }

        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(work_dir.join("conf")).unwrap();

        let app_flags = work_dir.join("conf/app.flags");
        let env_flags = work_dir.join("conf/env.flags");
        fs::write(&app_flags, "+UseSerialGC\n-UsePerfData\n").unwrap();
        fs::write(&env_flags, "TieredStopAtLevel=1\n").unwrap();

        let cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                "-XX:Flags=conf/app.flags".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir.clone()),
        };

        let fp1 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert!(!crate::hash::is_uncacheable_inputs_hash(&fp1));

        // Same-length edit to `-XX:Flags=` file invalidates worker_command_fingerprint.
        fs::write(&app_flags, "+UseSerialGC\n+UsePerfData\n").unwrap();
        let fp2 = worker_command_fingerprint(&cmd, &["jvm"]);
        assert_ne!(fp1, fp2);

        // Missing or empty `-XX:Flags=` marks worker_command_fingerprint uncacheable.
        let missing_cmd = WorkerCommand {
            program: "/usr/bin/java".to_string(),
            args: vec![
                "-XX:Flags=conf/missing.flags".to_string(),
                "dev.rewind.agent.RewindRunner".to_string(),
            ],
            env: Vec::new(),
            cwd: Some(work_dir),
        };
        assert!(crate::hash::is_uncacheable_inputs_hash(
            &worker_command_fingerprint(&missing_cmd, &["jvm"])
        ));

        // `JAVA_TOOL_OPTIONS` `-XX:Flags=` invalidates inherited env digest and env opts fingerprint.
        std::env::set_var(
            "JAVA_TOOL_OPTIONS",
            format!("-XX:Flags={}", env_flags.display()),
        );
        let mut req = test_req(RunMode::Check, 1);
        req.runtime = RuntimeKind::Jvm;
        req.runtime_version = "21.0.5".to_string();
        req.no_cache = false;

        let d1 = effective_inherited_env_digest(&req);
        let (efp1, unc1) = jvm_env_options_fingerprint(&[], None, true);
        assert!(!unc1);
        assert!(!efp1.is_empty());

        fs::write(&env_flags, "TieredStopAtLevel=2\n").unwrap();
        let d2 = effective_inherited_env_digest(&req);
        let (efp2, _) = jvm_env_options_fingerprint(&[], None, true);
        assert_ne!(d1, d2);
        assert_ne!(efp1, efp2);

        use std::sync::atomic::{AtomicUsize, Ordering};
        struct SimpleFlagsAdapter(WorkerCommand, AtomicUsize);
        impl WorkerAdapter for SimpleFlagsAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.1.fetch_add(1, Ordering::SeqCst);
                let script = cache_test_script(Some(CACHE_TEST_EVENTS), true, CACHE_TEST_RESULT);
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
            fn launch_fingerprint(&self, req: &RunRequest) -> String {
                let (efp, unc) = jvm_env_options_fingerprint(
                    &self.0.env,
                    self.0.cwd.as_deref(),
                    !req.perturbations.scrub_env,
                );
                let fp = worker_command_fingerprint(&self.0, &["jvm", &efp]);
                if unc && !crate::hash::is_uncacheable_inputs_hash(&fp) {
                    format!("{}{fp}", crate::hash::UNCACHEABLE_INPUTS_HASH_PREFIX)
                } else {
                    fp
                }
            }
        }
        let store = RunStore::new(dir.path().join("store"));
        let adapter = SimpleFlagsAdapter(cmd, AtomicUsize::new(0));
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert!(execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        fs::write(&app_flags, "-UseSerialGC\n+UsePerfData\n").unwrap();
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        fs::write(&env_flags, "TieredStopAtLevel=3\n").unwrap();
        assert!(!execute_single_run_detailed(&store, &adapter, &req).unwrap().cache_hit);
        assert_eq!(adapter.1.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn ac_rust_09_xml_escape_filters_illegal_xml10_control_chars_while_preserving_valid_chars() {
        let raw = "a&b<c>d\"e'f\t\n\r\x00\x07\x08\x0b\x0c\x1b[31mFAILED\x1b[0m\x1f café 🚀\u{FFFE}\u{FFFF}";
        let escaped = xml_escape(raw);
        assert_eq!(
            escaped,
            "a&amp;b&lt;c&gt;d&quot;e&apos;f\t\n\r[31mFAILED[0m café 🚀"
        );
        for ch in escaped.chars() {
            assert!(
                is_valid_xml_1_0_char(ch),
                "unexpected invalid XML 1.0 char U+{:04X} in `{escaped}`",
                ch as u32
            );
        }

        let dir = tempdir().unwrap();
        let junit_path = dir.path().join("ansi_junit.xml");
        let rec = RunRecord {
            format_version: 1,
            run_id: "run_\x1b_1".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: "tests/test_ansi.py::test_\x07x".to_string(),
            command: vec!["python".to_string()],
            inputs_hash: "sha256:test".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 5,
            virtual_time_ns: 50,
            event_count: 1,
            event_hash: "sha256:ev".to_string(),
            failure: Some(FailureInfo {
                kind: "assertion\x1b[0m".to_string(),
                message: "\x1b[31mAssertionError\x1b[0m:\tline1\nline2\r\ncafé 🚀\x00".to_string(),
                step: Some(1),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            started_at_utc: "2026-01-01T00:00:00Z".to_string(),
            duration_ms: 10,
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
        };
        write_junit_xml(&junit_path, "suite\x1b[31m", &[rec]).unwrap();
        let xml = fs::read_to_string(&junit_path).unwrap();
        assert!(!xml.contains('\x1b'));
        assert!(!xml.contains('\x00'));
        assert!(!xml.contains('\x07'));
        assert!(xml.contains("[31mAssertionError[0m:\tline1\nline2\r\ncafé 🚀"));
        for ch in xml.chars() {
            assert!(
                is_valid_xml_1_0_char(ch),
                "invalid XML 1.0 char U+{:04X} emitted into JUnit XML",
                ch as u32
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ah_rust_13_child_kill_guard_wait_with_cancel_forwards_signal_and_reaps_group() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicI32, Ordering};

        let dir = tempdir().unwrap();
        let child_pid_file = dir.path().join("sleeper.pid");
        let script = dir.path().join("group.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 300 &\necho $! > \"{}\"\nwait\n",
                child_pid_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut cmd = Command::new(&script);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let child = cmd.spawn().unwrap();
        let mut guard = ChildKillGuard::from_group_leader(child);

        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while !child_pid_file.is_file() && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(child_pid_file.is_file(), "child did not start sleeper");

        let cancel_sig = AtomicI32::new(15);
        let outcome = guard
            .wait_with_cancel(|| {
                let s = cancel_sig.load(Ordering::SeqCst);
                (s != 0).then_some(s)
            })
            .unwrap();
        assert_eq!(outcome, CancelWaitOutcome::Cancelled(15));
        drop(guard);

        let sleeper_pid = fs::read_to_string(&child_pid_file).unwrap().trim().to_string();
        assert!(!sleeper_pid.is_empty());
        let check = Command::new("kill")
            .args(["-0", &sleeper_pid])
            .status()
            .unwrap();
        assert!(
            !check.success(),
            "background sleeper {sleeper_pid} must be reaped/killed when cancelled"
        );
    }
}
