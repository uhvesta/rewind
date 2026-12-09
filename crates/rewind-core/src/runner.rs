use crate::events::{
    compute_event_hash, find_replay_divergence, find_schedule_divergence,
    read_and_validate_events,
};
use crate::prng::{SplitMix64, SCRUB_ENV_SALT};
use crate::schedule::Schedule;
use crate::schema::{
    CanonicalEvent, DivergenceInfo, EventKind, FailureInfo, PerturbationConfig, RunRecord,
    RunStatus, RuntimeKind, StrategyKind, WorkerConfig, WorkerResult, DEFAULT_LOCALE,
    DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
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
        let default_locale = req.locale.is_empty() || req.locale == DEFAULT_LOCALE;
        for (k, v) in &worker_cmd.env {
            if k == "LC_ALL" && v == "C" && default_locale {
                continue;
            }
            cmd.env(k, v);
        }
        cmd.env("REWIND_CONFIG", config_path).env(
            "REWIND_UNMANAGED_BLOCK_MS",
            req.unmanaged_block_ms.to_string(),
        );
        let (user, tz, lang) = scrubbed_env_for_seed(req.seed);
        cmd.env("USER", user).env("TZ", tz).env("LANG", lang);
    } else {
        cmd.env("REWIND_CONFIG", config_path).env(
            "REWIND_UNMANAGED_BLOCK_MS",
            req.unmanaged_block_ms.to_string(),
        );
        for (k, v) in &worker_cmd.env {
            cmd.env(k, v);
        }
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
}

pub fn execute_single_run(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    req: &RunRequest,
) -> Result<RunRecord> {
    let fork_tag = match &req.mode {
        RunMode::Check => String::new(),
        RunMode::Replay { parent_run_id, .. } => format!("replay:{parent_run_id}"),
        RunMode::Fork {
            parent_run_id,
            from_step,
            ..
        } => format!("fork:{parent_run_id}@{from_step}"),
    };

    let base_id = RunStore::compute_base_run_id(
        req.runtime,
        &req.target,
        &req.inputs_hash,
        req.strategy,
        req.seed,
        req.depth,
        &fork_tag,
    );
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

    let config_path = abs_run_dir.join(".worker_config.json");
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
        pct_horizon: req.pct_horizon,
        conflict_sites: req.conflict_sites.clone(),
    };
    fs::write(&config_path, serde_json::to_string_pretty(&worker_config)?)
        .with_context(|| format!("failed to write {}", config_path.display()))?;

    let worker_cmd = adapter.build_command(req, &abs_run_dir, &config_path)?;
    let mut full_command = Vec::with_capacity(1 + worker_cmd.args.len());
    full_command.push(worker_cmd.program.clone());
    full_command.extend(worker_cmd.args.iter().cloned());

    let stdout_file = File::create(abs_run_dir.join("stdout.log"))?;
    let stderr_file = File::create(abs_run_dir.join("stderr.log"))?;

    let started_at_utc = Utc::now().to_rfc3339();
    let timer = Instant::now();

    let mut cmd = Command::new(&worker_cmd.program);
    cmd.args(&worker_cmd.args)
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    apply_worker_env(&mut cmd, req, &worker_cmd, &config_path);
    if let Some(cwd) = &worker_cmd.cwd {
        cmd.current_dir(cwd);
    }

    let child_exit = cmd.status();
    let duration_ms = timer.elapsed().as_millis() as u64;

    let result_path = abs_run_dir.join(".worker_result.json");
    let worker_result: WorkerResult = match (child_exit, fs::read_to_string(&result_path)) {
        (_, Ok(result_text)) => match serde_json::from_str(&result_text) {
            Ok(parsed) => parsed,
            Err(e) => WorkerResult {
                status: RunStatus::Error,
                exit_code: 1,
                steps: 0,
                virtual_time_ns: 0,
                event_count: None,
                event_hash: None,
                failure: Some(FailureInfo {
                    kind: "nonzero_exit".to_string(),
                    message: format!("invalid .worker_result.json: {e}"),
                    step: None,
                    thread: None,
                    location: None,
                    deadlock: None,
                    divergence: None,
                }),
            },
        },
        (Ok(status), Err(_)) => {
            let raw_code = status.code().unwrap_or(1);
            let code = if raw_code == 0 { 1 } else { raw_code };
            let log_tail = read_worker_log_tail(&abs_run_dir);
            WorkerResult {
                status: RunStatus::Error,
                exit_code: code,
                steps: 0,
                virtual_time_ns: 0,
                event_count: None,
                event_hash: None,
                failure: Some(FailureInfo {
                    kind: "nonzero_exit".to_string(),
                    message: if log_tail.is_empty() {
                        format!("worker exited with status {raw_code} without .worker_result.json")
                    } else {
                        format!("worker exited with status {raw_code}: {log_tail}")
                    },
                    step: None,
                    thread: None,
                    location: None,
                    deadlock: None,
                    divergence: None,
                }),
            }
        }
        (Err(e), Err(_)) => WorkerResult {
            status: RunStatus::Error,
            exit_code: 1,
            steps: 0,
            virtual_time_ns: 0,
            event_count: None,
            event_hash: None,
            failure: Some(FailureInfo {
                kind: "nonzero_exit".to_string(),
                message: format!("failed to spawn worker '{}': {e}", worker_cmd.program),
                step: None,
                thread: None,
                location: None,
                deadlock: None,
                divergence: None,
            }),
        },
    };

    let mut status = worker_result.status;
    let mut exit_code = worker_result.exit_code;
    let mut steps = worker_result.steps;
    let mut failure = worker_result.failure;

    let events_path = abs_run_dir.join("events.jsonl");
    let (events, event_count, event_hash) = if events_path.is_file() {
        match read_and_validate_events(&events_path) {
            Ok((evs, hash)) => {
                let count = evs.len() as u64;
                (evs, count, hash)
            }
            Err(e) => {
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
                (Vec::new(), 0, compute_event_hash(b""))
            }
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
        (Vec::new(), 0, compute_event_hash(b""))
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
            if status != RunStatus::Error {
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
            if status != RunStatus::Error && *from_step > 0 {
                let parent_events_file = parent_dir.join("events.jsonl");
                if parent_events_file.is_file() {
                    let (parent_events, _) = read_and_validate_events(&parent_events_file)?;
                    if let Some(div) = verify_fork_prefix(&parent_events, &events, *from_step) {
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

    let _ = fs::remove_file(&config_path);
    let _ = fs::remove_file(&result_path);

    let record = RunRecord {
        format_version: 1,
        run_id: run_id.clone(),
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
        perturbations: req.perturbations.clone(),
    };

    store.write_run_record(&abs_run_dir, &record)?;
    Ok(record)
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

fn run_seeds_with_jobs<F>(seeds: Vec<u64>, jobs: Option<usize>, run_one: F) -> Result<Vec<RunRecord>>
where
    F: Fn(u64) -> Result<RunRecord> + Sync + Send,
{
    run_items_with_jobs(seeds, jobs, run_one)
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

fn calibrate_conflict_sites_from_first(
    store: &RunStore,
    template_req: &RunRequest,
    first_rec: &RunRecord,
) -> Vec<String> {
    if !template_req.conflict_sites.is_empty() {
        return template_req.conflict_sites.clone();
    }
    let Ok((_, run_dir)) = store.resolve_run(&first_rec.run_id) else {
        return Vec::new();
    };
    let Ok((events, _)) = store.read_run_events(&run_dir) else {
        return Vec::new();
    };
    extract_conflict_sites(&events)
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

    let records: Vec<RunRecord> = if num_seeds > 1
        && matches!(
            template_req.strategy,
            StrategyKind::Pct | StrategyKind::PctSync | StrategyKind::Conflict
        ) {
        let mut first_req = template_req.clone();
        first_req.seed = seeds[0];
        let first_rec = execute_single_run(store, adapter, &first_req)?;

        let calibrated_horizon = calibrate_horizon_from_first(template_req, &first_rec);
        let calibrated_sites = if template_req.strategy == StrategyKind::Conflict {
            calibrate_conflict_sites_from_first(store, template_req, &first_rec)
        } else {
            template_req.conflict_sites.clone()
        };

        let rest_records = run_seeds_with_jobs(seeds[1..].to_vec(), jobs, |seed| {
            let mut req = template_req.clone();
            req.seed = seed;
            req.pct_horizon = calibrated_horizon;
            req.conflict_sites = calibrated_sites.clone();
            execute_single_run(store, adapter, &req)
        })?;

        let mut all = Vec::with_capacity(1 + rest_records.len());
        all.push(first_rec);
        all.extend(rest_records);
        all
    } else {
        run_seeds_with_jobs(seeds, jobs, |seed| {
            let mut req = template_req.clone();
            req.seed = seed;
            execute_single_run(store, adapter, &req)
        })?
    };

    Ok(finalize_batch_records(store, records, keep_passing))
}

/// Execute a batch of `check` runs, optionally cycling through a deterministic strategy portfolio.
///
/// When `portfolio` is `None`, delegates directly to [`execute_check_batch`].
/// When `portfolio` is `Some(strategies)` and `num_seeds > 1`, seed 0 runs with
/// `StrategyKind::Pct` to auto-calibrate `pct_horizon` and `conflict_sites`, and
/// remaining seeds `1..num_seeds` cycle across `strategies` while receiving both calibrations.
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

    let mut first_req = template_req.clone();
    first_req.seed = seeds[0];
    first_req.strategy = StrategyKind::Pct;
    let first_rec = execute_single_run(store, adapter, &first_req)?;

    let calibrated_horizon = calibrate_horizon_from_first(template_req, &first_rec);
    let calibrated_sites = calibrate_conflict_sites_from_first(store, template_req, &first_rec);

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
        execute_single_run(store, adapter, &req)
    })?;

    let mut all = Vec::with_capacity(1 + rest_records.len());
    all.push(first_rec);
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
}
