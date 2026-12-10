use crate::cache::{
    compute_cache_key, is_no_cache_env, is_replayable_deterministic_pass, CacheKeyInput,
    CachedPassResult, ResultCache, CACHE_FORMAT_VERSION,
};
use crate::events::{
    compute_event_hash, find_replay_divergence, find_schedule_divergence,
    read_and_validate_events,
};
use crate::prng::{SplitMix64, SCRUB_ENV_SALT};
use crate::schedule::Schedule;
use crate::schema::{
    CanonicalEvent, DivergenceInfo, EventKind, FailureInfo, PerturbationConfig, RunRecord,
    RunStatus, RuntimeKind, StrategyKind, WorkerConfig, WorkerResult, DEFAULT_LOCALE,
    DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS, DEFAULT_WALL_TIMEOUT_MS,
};
use crate::store::RunStore;
use anyhow::{Context, Result};
use chrono::Utc;
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

/// RAII guard that keeps a child's piped stdin open and kills + reaps the child on drop or timeout.
pub struct ChildKillGuard {
    child: Option<std::process::Child>,
    stdin: Option<std::process::ChildStdin>,
}

impl ChildKillGuard {
    /// Wrap a spawned `Child`, taking ownership of its piped `stdin` while keeping it open.
    pub fn from_child(mut child: std::process::Child) -> Self {
        let stdin = child.stdin.take();
        Self {
            child: Some(child),
            stdin,
        }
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

    pub fn kill_and_reap(&mut self) {
        self.close_stdin();
        if let Some(mut child) = self.child.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.child.as_mut() {
            Some(child) => child.try_wait(),
            None => Ok(None),
        }
    }

    pub fn wait_with_timeout(&mut self, timeout: std::time::Duration) -> Result<WaitOutcome> {
        if self.child.is_none() {
            anyhow::bail!("child process handle is absent");
        }
        let deadline = Instant::now() + timeout;
        let mut sleep_dur = std::time::Duration::from_micros(500);
        let max_sleep = std::time::Duration::from_millis(20);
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
            std::thread::sleep(sleep_dur.min(remaining));
            sleep_dur = (sleep_dur * 2).min(max_sleep);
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
    let default_locale = req.locale.is_empty() || req.locale == DEFAULT_LOCALE;

    for (k, v) in extra_env {
        if req.perturbations.scrub_env && k == "LC_ALL" && v == "C" && default_locale {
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

    if req.perturbations.scrub_env {
        let (user, tz, lang) = scrubbed_env_for_seed(req.seed);
        env.insert("USER".to_string(), user.to_string());
        env.insert("TZ".to_string(), tz.to_string());
        env.insert("LANG".to_string(), lang.to_string());
    }

    env
}

fn apply_worker_env(
    cmd: &mut Command,
    req: &RunRequest,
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
    for (k, v) in build_worker_env_map(req, &worker_cmd.env) {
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
}

fn normalize_run_env_defaults(req: &RunRequest) -> (u32, String, String) {
    let virtual_cpus = if req.virtual_cpus == 0 {
        DEFAULT_VIRTUAL_CPUS
    } else {
        req.virtual_cpus
    };
    let timezone = if req.timezone.is_empty() {
        DEFAULT_TIMEZONE.to_string()
    } else {
        req.timezone.clone()
    };
    let locale = if req.locale.is_empty() {
        DEFAULT_LOCALE.to_string()
    } else {
        req.locale.clone()
    };
    (virtual_cpus, timezone, locale)
}

fn base_run_id_for_req(req: &RunRequest) -> String {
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

fn error_worker_result(exit_code: i32, kind: &str, message: String) -> WorkerResult {
    WorkerResult {
        status: RunStatus::Error,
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
    }
}

pub(crate) struct PreparedRun {
    pub(crate) run_id: String,
    pub(crate) abs_run_dir: PathBuf,
    pub(crate) worker_config: WorkerConfig,
    pub(crate) parent_run_id: Option<String>,
    pub(crate) fork_from_step: Option<u64>,
    pub(crate) effective_pass_fast: bool,
    pub(crate) virtual_cpus: u32,
    pub(crate) timezone: String,
    pub(crate) locale: String,
}

/// Check `ResultCache` for a matching deterministic pass before launching a worker.
pub(crate) fn check_result_cache(
    store: &RunStore,
    req: &RunRequest,
) -> Result<(Option<(ResultCache, String)>, Option<SingleRunOutcome>)> {
    if req.mode != RunMode::Check
        || req.debug
        || req.no_cache
        || is_no_cache_env()
        || req.forced_step.is_some()
        || req.forced_tid.is_some()
        || req.record_branch_points
    {
        return Ok((None, None));
    }

    let (virtual_cpus, timezone, locale) = normalize_run_env_defaults(req);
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
    });

    let Some(cached) = cache.get(&cache_key) else {
        return Ok((Some((cache, cache_key)), None));
    };

    let base_id = base_run_id_for_req(req);
    let (run_id, run_dir) = store.allocate_run_dir(&base_id)?;
    let abs_run_dir = fs::canonicalize(&run_dir).unwrap_or_else(|_| run_dir.clone());
    let record = RunRecord {
        format_version: 1,
        run_id,
        runtime: req.runtime,
        runtime_version: req.runtime_version.clone(),
        target: req.target.clone(),
        command: Vec::new(),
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
        perturbations: req.perturbations.clone(),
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

pub(crate) fn prepare_run(store: &RunStore, req: &RunRequest) -> Result<PreparedRun> {
    let base_id = base_run_id_for_req(req);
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

    let (virtual_cpus, timezone, locale) = normalize_run_env_defaults(req);
    let effective_pass_fast = req.pass_fast && req.mode == RunMode::Check && !req.debug;

    let worker_config = WorkerConfig {
        run_id: run_id.clone(),
        run_dir: abs_run_dir.to_string_lossy().into_owned(),
        mode: mode_str,
        strategy: req.strategy,
        seed: req.seed,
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
        pass_fast: effective_pass_fast,
        first_concurrent_step: req.first_concurrent_step,
        last_concurrent_step: req.last_concurrent_step,
        pct_horizon: req.pct_horizon,
        conflict_sites: req.conflict_sites.clone(),
        forced_step: req.forced_step,
        forced_tid: req.forced_tid,
        record_branch_points: req.record_branch_points,
    };

    Ok(PreparedRun {
        run_id,
        abs_run_dir,
        worker_config,
        parent_run_id,
        fork_from_step,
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
    let PreparedRun {
        run_id,
        abs_run_dir,
        worker_config: _,
        parent_run_id,
        fork_from_step,
        effective_pass_fast,
        virtual_cpus,
        timezone,
        locale,
    } = prepared;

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
    } else if let (true, RunStatus::Pass, None, Some(h), Some(cnt)) = (
        effective_pass_fast,
        status,
        &failure,
        worker_result
            .event_hash
            .as_deref()
            .filter(|h| !h.trim().is_empty()),
        worker_result.event_count,
    ) {
        (Vec::new(), cnt, h.to_string(), false)
    } else if is_wall_timeout {
        steps = 0;
        (Vec::new(), 0, compute_event_hash(b""), false)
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
        (Vec::new(), 0, compute_event_hash(b""), false)
    };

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
            if !matches!(status, RunStatus::Error | RunStatus::Timeout) {
                let parent_json = fs::read_to_string(parent_dir.join("run.json"))?;
                let parent_record: RunRecord = serde_json::from_str(&parent_json)?;
                if event_hash != parent_record.event_hash {
                    let parent_events_file = parent_dir.join("events.jsonl");
                    let div = if parent_events_file.is_file() {
                        let (parent_events, _) = read_and_validate_events(&parent_events_file)?;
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
            if status != RunStatus::Error && effective_prefix_end > 0 {
                let parent_events_file = parent_dir.join("events.jsonl");
                if parent_events_file.is_file() {
                    let (parent_events, _) = read_and_validate_events(&parent_events_file)?;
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

    if req.perturbations.step_cost_ns.unwrap_or(0) > 0 && !is_wall_timeout {
        if status == RunStatus::Timeout {
            if let Some(ref mut f) = failure {
                f.kind = "timing_margin".to_string();
            } else {
                failure = Some(FailureInfo {
                    kind: "timing_margin".to_string(),
                    message: "run timed out under step-cost virtual-time dilation".to_string(),
                    step: None,
                    thread: None,
                    location: None,
                    deadlock: None,
                    divergence: None,
                });
            }
        } else if status == RunStatus::Fail {
            if let Some(ref mut f) = failure {
                if is_assertion_or_timeout_failure(f) {
                    f.kind = "timing_margin".to_string();
                }
            }
        }
    }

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

    let record = RunRecord {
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
        perturbations: req.perturbations.clone(),
    };

    store.write_run_record(&abs_run_dir, &record)?;

    if let Some((cache, cache_key)) = cache_info {
        let events_opt = if events_parsed {
            Some(events.as_slice())
        } else {
            None
        };
        if is_replayable_deterministic_pass(
            record.status,
            record.failure.is_some(),
            &record.event_hash,
            events_opt,
            worker_result.had_unmanaged,
            worker_result.had_external_io,
            record.replayable,
        ) {
            let entry = CachedPassResult {
                format_version: CACHE_FORMAT_VERSION,
                cache_key,
                event_hash: record.event_hash.clone(),
                event_count: record.event_count,
                steps: record.steps,
                virtual_time_ns: record.virtual_time_ns,
                first_concurrent_step,
                last_concurrent_step,
                conflict_sites: conflict_sites.clone(),
                cached_at_utc: Utc::now().to_rfc3339(),
            };
            let _ = cache.put(&entry);
        }
    }

    Ok(SingleRunOutcome {
        record,
        first_concurrent_step,
        last_concurrent_step,
        conflict_sites,
        cache_hit: false,
    })
}

/// Execute a single run via `adapter` (or return a `ResultCache` hit) and return detailed metadata.
pub fn execute_single_run_detailed(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
) -> Result<SingleRunOutcome> {
    let (cache_info, cached_outcome) = check_result_cache(store, req)?;
    if let Some(outcome) = cached_outcome {
        return Ok(outcome);
    }

    let prepared = prepare_run(store, req)?;
    let config_path = prepared.abs_run_dir.join(".worker_config.json");
    fs::write(
        &config_path,
        serde_json::to_string_pretty(&prepared.worker_config)?,
    )
    .with_context(|| format!("failed to write {}", config_path.display()))?;

    let worker_cmd = adapter.build_command(req, &prepared.abs_run_dir, &config_path)?;
    let mut full_command = Vec::with_capacity(1 + worker_cmd.args.len());
    full_command.push(worker_cmd.program.clone());
    full_command.extend(worker_cmd.args.iter().cloned());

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
    apply_worker_env(&mut cmd, req, &worker_cmd, &config_path);
    if let Some(cwd) = &worker_cmd.cwd {
        cmd.current_dir(cwd);
    }

    let spawn_wait = match cmd.spawn() {
        Ok(child) => {
            let mut guard = ChildKillGuard::from_child(child);
            Ok(guard.wait_with_timeout(std::time::Duration::from_millis(wall_timeout_ms))?)
        }
        Err(e) => Err(e),
    };
    let duration_ms = timer.elapsed().as_millis() as u64;

    let result_path = prepared.abs_run_dir.join(".worker_result.json");
    let worker_result: WorkerResult = match spawn_wait {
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
        },
        Ok(WaitOutcome::Exited(status)) => match fs::read_to_string(&result_path) {
            Ok(result_text) => match serde_json::from_str(&result_text) {
                Ok(parsed) => parsed,
                Err(e) => error_worker_result(
                    1,
                    "nonzero_exit",
                    format!("invalid .worker_result.json: {e}"),
                ),
            },
            Err(_) => {
                let raw_code = status.code().unwrap_or(1);
                let code = if raw_code == 0 { 1 } else { raw_code };
                let log_tail = read_worker_log_tail(&prepared.abs_run_dir);
                let msg = if log_tail.is_empty() {
                    format!("worker exited with status {raw_code} without .worker_result.json")
                } else {
                    format!("worker exited with status {raw_code}: {log_tail}")
                };
                error_worker_result(code, "nonzero_exit", msg)
            }
        },
        Err(e) => match fs::read_to_string(&result_path) {
            Ok(result_text) => match serde_json::from_str(&result_text) {
                Ok(parsed) => parsed,
                Err(parse_err) => error_worker_result(
                    1,
                    "nonzero_exit",
                    format!("invalid .worker_result.json: {parse_err}"),
                ),
            },
            Err(_) => error_worker_result(
                1,
                "nonzero_exit",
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

pub fn execute_single_run(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
) -> Result<RunRecord> {
    Ok(execute_single_run_detailed(store, adapter, req)?.record)
}

fn verify_fork_prefix(
    parent_events: &[CanonicalEvent],
    actual_events: &[CanonicalEvent],
    from_step: u64,
) -> Option<DivergenceInfo> {
    let parent_prefix: Vec<CanonicalEvent> = parent_events
        .iter()
        .filter(|e| e.step >= 1 && e.step <= from_step)
        .cloned()
        .collect();
    let actual_prefix: Vec<CanonicalEvent> = actual_events
        .iter()
        .filter(|e| e.step >= 1 && e.step <= from_step)
        .cloned()
        .collect();
    let (_shared, div) = find_schedule_divergence(&parent_prefix, &actual_prefix);
    div
}

fn read_log_tail(path: &Path) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = trimmed.lines().rev().take(6).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join(" | ")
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
        if !ev.res.is_empty() {
            sites
                .entry(ev.res.clone())
                .or_default()
                .insert(ev.tid.clone());
        }
        if !ev.loc.is_empty() {
            sites
                .entry(ev.loc.clone())
                .or_default()
                .insert(ev.tid.clone());
        }
    }
    sites
        .into_iter()
        .filter_map(|(site, tids)| (tids.len() >= 2).then_some(site))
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

fn create_warm_pool_if_available(
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_seeds: u64,
    jobs: Option<usize>,
) -> Result<Option<WarmWorkerPool>> {
    if num_seeds <= 1 || template_req.debug {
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
            wall_timeout_ms: effective_wall_timeout_ms(template_req.wall_timeout_ms),
            ..WarmWorkerPoolConfig::default()
        },
    )))
}

fn run_batch_item(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
    run_index: usize,
    warm_pool: Option<&WarmWorkerPool>,
) -> Result<SingleRunOutcome> {
    if let Some(pool) = warm_pool {
        pool.execute_run(store, adapter, req, run_index)
    } else {
        execute_single_run_detailed(store, adapter, req)
    }
}

fn finalize_batch_records(
    store: &RunStore,
    mut records: Vec<RunRecord>,
    keep_passing: usize,
) -> CheckBatchResult {
    // Sort deterministically by seed order
    records.sort_by_key(|r| r.seed);

    let mut retained_passing = Vec::new();
    let mut failed_runs = Vec::new();

    for rec in &records {
        if rec.status.is_pass() {
            if retained_passing.len() < keep_passing {
                retained_passing.push(rec.clone());
            } else {
                let _ = store.delete_run(&rec.run_id);
            }
        } else {
            failed_runs.push(rec.clone());
        }
    }

    CheckBatchResult {
        records,
        retained_passing,
        failed_runs,
    }
}

pub fn execute_check_batch(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_seeds: u64,
    jobs: Option<usize>,
    keep_passing: usize,
) -> Result<CheckBatchResult> {
    let seeds: Vec<u64> = (0..num_seeds)
        .map(|i| template_req.seed.wrapping_add(i))
        .collect();

    if seeds.is_empty() {
        return Ok(finalize_batch_records(store, Vec::new(), keep_passing));
    }

    let warm_pool = create_warm_pool_if_available(adapter, template_req, num_seeds, jobs)?;

    let records: Vec<RunRecord> = if num_seeds > 1
        && matches!(
            template_req.strategy,
            StrategyKind::Pct | StrategyKind::PctSync | StrategyKind::Conflict | StrategyKind::Guided
        ) {
        let mut first_req = template_req.clone();
        first_req.seed = seeds[0];
        first_req.pass_fast = false;
        let first_outcome =
            run_batch_item(store, adapter, &first_req, 0, warm_pool.as_ref())?;

        let calibrated_horizon = calibrate_horizon_from_first(template_req, &first_outcome.record);
        let calibrated_sites = if matches!(
            template_req.strategy,
            StrategyKind::Conflict | StrategyKind::Guided
        ) {
            calibrate_conflict_sites_from_outcome(store, template_req, &first_outcome)
        } else {
            template_req.conflict_sites.clone()
        };
        let calibrated_first_concurrent = template_req
            .first_concurrent_step
            .or(first_outcome.first_concurrent_step);
        let calibrated_last_concurrent = template_req
            .last_concurrent_step
            .or(first_outcome.last_concurrent_step);

        let indexed_rest: Vec<(usize, u64)> = seeds.iter().copied().enumerate().skip(1).collect();
        let rest_records = run_items_with_jobs(indexed_rest, jobs, |(idx, seed)| {
            let mut req = template_req.clone();
            req.seed = seed;
            req.pct_horizon = calibrated_horizon;
            req.conflict_sites = calibrated_sites.clone();
            req.first_concurrent_step = calibrated_first_concurrent;
            req.last_concurrent_step = calibrated_last_concurrent;
            req.pass_fast = template_req.pass_fast || !template_req.debug;
            Ok(run_batch_item(store, adapter, &req, idx, warm_pool.as_ref())?.record)
        })?;

        let mut all = Vec::with_capacity(1 + rest_records.len());
        all.push(first_outcome.record);
        all.extend(rest_records);
        all
    } else {
        let indexed_seeds: Vec<(usize, u64)> = seeds.iter().copied().enumerate().collect();
        run_items_with_jobs(indexed_seeds, jobs, |(idx, seed)| {
            let mut req = template_req.clone();
            req.seed = seed;
            if num_seeds > 1 && (seed != seeds[0] || keep_passing == 0) {
                req.pass_fast = template_req.pass_fast || !template_req.debug;
            }
            Ok(run_batch_item(store, adapter, &req, idx, warm_pool.as_ref())?.record)
        })?
    };

    Ok(finalize_batch_records(store, records, keep_passing))
}

/// Execute a batch of `check` runs, optionally cycling through a deterministic strategy portfolio.
///
/// When `portfolio` is `None`, delegates directly to [`execute_check_batch`].
/// When `portfolio` is `Some(strategies)` and `num_seeds > 1`, seed 0 runs with
/// `StrategyKind::Pct` to auto-calibrate `pct_horizon`, `conflict_sites`, and the
/// concurrent step window, and remaining seeds `1..num_seeds` cycle across `strategies`
/// while receiving all calibrations.
pub fn execute_check_batch_portfolio(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    num_seeds: u64,
    jobs: Option<usize>,
    keep_passing: usize,
    portfolio: Option<&[StrategyKind]>,
) -> Result<CheckBatchResult> {
    let Some(strategies) = portfolio.filter(|s| !s.is_empty()) else {
        return execute_check_batch(store, adapter, template_req, num_seeds, jobs, keep_passing);
    };

    if num_seeds == 0 {
        return Ok(finalize_batch_records(store, Vec::new(), keep_passing));
    }

    if num_seeds == 1 {
        let mut req = template_req.clone();
        req.strategy = strategies
            .first()
            .copied()
            .unwrap_or(StrategyKind::Wakeup);
        let rec = execute_single_run(store, adapter, &req)?;
        return Ok(finalize_batch_records(store, vec![rec], keep_passing));
    }

    let seeds: Vec<u64> = (0..num_seeds)
        .map(|i| template_req.seed.wrapping_add(i))
        .collect();

    let warm_pool = create_warm_pool_if_available(adapter, template_req, num_seeds, jobs)?;

    let mut first_req = template_req.clone();
    first_req.seed = seeds[0];
    first_req.strategy = StrategyKind::Pct;
    first_req.pass_fast = false;
    let first_outcome = run_batch_item(store, adapter, &first_req, 0, warm_pool.as_ref())?;

    let calibrated_horizon = calibrate_horizon_from_first(template_req, &first_outcome.record);
    let calibrated_sites =
        calibrate_conflict_sites_from_outcome(store, template_req, &first_outcome);
    let calibrated_first_concurrent = template_req
        .first_concurrent_step
        .or(first_outcome.first_concurrent_step);
    let calibrated_last_concurrent = template_req
        .last_concurrent_step
        .or(first_outcome.last_concurrent_step);

    let indexed_rest: Vec<(usize, u64)> = seeds
        .iter()
        .copied()
        .enumerate()
        .skip(1)
        .collect();

    let rest_records = run_items_with_jobs(indexed_rest, jobs, |(idx, seed)| {
        let mut req = template_req.clone();
        req.seed = seed;
        req.strategy = strategies[(idx - 1) % strategies.len()];
        req.pct_horizon = calibrated_horizon;
        req.conflict_sites = calibrated_sites.clone();
        req.first_concurrent_step = calibrated_first_concurrent;
        req.last_concurrent_step = calibrated_last_concurrent;
        req.pass_fast = template_req.pass_fast || !template_req.debug;
        Ok(run_batch_item(store, adapter, &req, idx, warm_pool.as_ref())?.record)
    })?;

    let mut all = Vec::with_capacity(1 + rest_records.len());
    all.push(first_outcome.record);
    all.extend(rest_records);

    Ok(finalize_batch_records(store, all, keep_passing))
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
            _ => out.push(ch),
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
mod tests {
    use super::*;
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
        assert_eq!(rec.status, RunStatus::Error);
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
        assert_eq!(rec3.status, RunStatus::Error);
        assert_eq!(rec3.event_count, 0);
        assert_eq!(rec3.steps, 0);
        assert_eq!(rec3.event_hash, compute_event_hash(b""));
        let msg3 = rec3.failure.as_ref().expect("failure info").message.as_str();
        assert!(msg3.contains("ImportError"), "unexpected msg3: {msg3}");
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
        assert_eq!(rec.perturbations, req.perturbations);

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
cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":{steps},"virtualTimeNs":0,"failure":null}}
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

    #[test]
    fn result_cache_hit_miss_bypass_and_exclusions_in_execute_single_run_detailed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _env_guard = ENV_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        std::env::remove_var("REWIND_NO_CACHE");

        struct EnvReset(Option<std::ffi::OsString>);
        impl Drop for EnvReset {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("REWIND_NO_CACHE", v),
                    None => std::env::remove_var("REWIND_NO_CACHE"),
                }
            }
        }
        let _reset = EnvReset(prev_no_cache);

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
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":123,"failure":null}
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
                    "external_io_event" => r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":0,"tid":"T0","kind":"EXTERNAL_IO","op":"socket","loc":"","res":"","detail":"io"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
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
        let _env_guard = ENV_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        std::env::remove_var("REWIND_NO_CACHE");
        struct EnvReset(Option<std::ffi::OsString>);
        impl Drop for EnvReset {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("REWIND_NO_CACHE", v),
                    None => std::env::remove_var("REWIND_NO_CACHE"),
                }
            }
        }
        let _reset = EnvReset(prev_no_cache);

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
        let _env_guard = ENV_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let prev_no_cache = std::env::var_os("REWIND_NO_CACHE");
        std::env::remove_var("REWIND_NO_CACHE");
        struct EnvReset(Option<std::ffi::OsString>);
        impl Drop for EnvReset {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("REWIND_NO_CACHE", v),
                    None => std::env::remove_var("REWIND_NO_CACHE"),
                }
            }
        }
        let _reset = EnvReset(prev_no_cache);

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
    fn step_cost_ns_recognizes_timing_margin_failure_kind() {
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

        // assertion under step_cost_ns -> timing_margin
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
            Some("timing_margin")
        );

        // virtual timeout under step_cost_ns -> timing_margin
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
            Some("timing_margin")
        );

        // virtual timeout with failure: null under step_cost_ns -> synthesized timing_margin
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
        assert_eq!(
            timeout_null_rec.failure.as_ref().map(|f| f.kind.as_str()),
            Some("timing_margin")
        );

        // exception mentioning TimeoutException under step_cost_ns -> timing_margin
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
            Some("timing_margin")
        );

        // deadlock under step_cost_ns -> NOT timing_margin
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
    }

    #[test]
    fn forced_worker_config_serializes_and_bypasses_result_cache() {
        use std::sync::atomic::{AtomicUsize, Ordering};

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
        let (cache_info, cached_outcome) = check_result_cache(&store, &forced_req).unwrap();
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
            let (ci, co) = check_result_cache(&store, &r).unwrap();
            assert!(ci.is_none());
            assert!(co.is_none());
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
}
