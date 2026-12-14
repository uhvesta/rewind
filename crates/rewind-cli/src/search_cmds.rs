//! Search, sweep, confirmation, and static/trace CLI handlers.
#![allow(dead_code)]

use crate::commands::{infer_check_runtime, RuntimeChoice};
use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg, store_flag};
use anyhow::{bail, Result};
use clap::Args;
use rewind_cli_common::cli::{
    parse_duration_ns, CheckArgs, CliGranularity, CliStrategy, PerturbationArgs,
};
use rewind_cli_common::commands::{
    flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe, CliBackend, ResolvedRunContext,
};
use rewind_core::bisect_time::{
    execute_bisect_time, execute_queue_delay_bisect, format_epoch_utc, parse_epoch_millis,
    BisectTimeConfig, BisectTimeReport, BisectVerdict, QueueDelayBisectConfig,
    QueueDelayBisectReport,
};
use rewind_core::blindspots::{
    audit_blindspots_command, audit_blindspots_from_files, BlindSpotCategory, BlindSpotReport,
};
use rewind_core::cluster::{cluster_runs, ClusterReport};
use rewind_core::confirm::{execute_confirm, ConfirmReport, ConfirmStatus};
use rewind_core::manifest::InputManifest;
use rewind_core::replay_fork::{reconstruct_junit_execution_order, ReplayForkPlan};
use rewind_core::runner::{execute_single_run, RunMode, RunRequest, WorkerAdapter};
use rewind_core::scan::{scan_directory, ScanFinding, ScanReport, SmellKind};
use rewind_core::schema::{
    RunRecord, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::sleep_sweep::{execute_sleep_sweep_with_signature, SleepSweepReport};
use rewind_core::store::{
    list_runs_across_stores, resolve_store_dir, resolve_store_for_run, RunStore,
};
use rewind_core::sweep_env::{execute_sweep_env, SweepEnvReport};
use rewindjvm_cli::{JvmBackend, JvmCliExtra};
use rewindpy_cli::{PythonBackend, PythonCliExtra};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// CLI arguments for `rewind confirm`.
#[derive(Clone, Debug, Args)]
pub struct ConfirmArgs {
    /// Run ID or unique prefix (>= 4 chars).
    #[arg(value_name = "RUN_ID")]
    pub run_id: String,

    /// Number of targeted fork attempts per ordering direction.
    #[arg(long, default_value_t = 12, value_name = "N")]
    pub attempts: usize,

    /// Override runtime (`auto` infers from parent `run.json`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,
}

/// CLI arguments for `rewind sleep-sweep`.
#[derive(Clone, Debug, Args)]
pub struct SleepSweepArgs {
    /// Target runtime (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Maximum scheduler steps per execution.
    #[arg(long, default_value_t = 100_000, value_name = "U64")]
    pub max_steps: u64,

    /// Virtual timeout per execution (e.g. `30s`, `500ms`).
    #[arg(long, default_value = "30s", value_name = "DUR")]
    pub timeout_virtual: String,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Expected failure signature expression(s) (`stack:...`, `assert:...`, `exception:...`, `rpc_status:...`, `rpc_method:...`).
    #[arg(long = "expected-signature", value_name = "EXPR")]
    pub expected_signature: Vec<String>,

    /// Path to an expected failure signature file (JSON or line-separated expressions).
    #[arg(long = "signature-file", value_name = "PATH")]
    pub signature_file: Option<PathBuf>,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,

    /// Target test or command to sweep.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TARGET",
        help_heading = "Arguments"
    )]
    pub target: Vec<String>,
}

/// CLI arguments for `rewind bisect-time`.
#[derive(Clone, Debug, Args)]
pub struct BisectTimeArgs {
    /// Lower bound epoch timestamp (RFC3339, `YYYY-MM-DD`, `<N>ms`, `<N>s`, or integer).
    #[arg(long, default_value = "2024-01-01T00:00:00Z", value_name = "DATE_OR_MS")]
    pub from_epoch: String,

    /// Upper bound epoch timestamp (RFC3339, `YYYY-MM-DD`, `<N>ms`, `<N>s`, or integer).
    #[arg(long, default_value = "2039-01-01T00:00:00Z", value_name = "DATE_OR_MS")]
    pub to_epoch: String,

    /// Binary search stopping tolerance in milliseconds (defaults to 1000ms for epochs, 1ms for --queue-delay).
    #[arg(long, value_name = "MS")]
    pub tolerance_ms: Option<i64>,

    /// Also probe canonical edge-case clock presets (`midnight`, `leap_day`, `y2038`, `dst`).
    #[arg(long)]
    pub probe_presets: bool,

    /// Bisect artificial executor/queue dispatch delay `[min_ms, max_ms]` instead of wall-clock epochs.
    #[arg(long, alias = "queue-delay-sweep")]
    pub queue_delay: bool,

    /// Lower bound artificial queue delay in milliseconds (implies `--queue-delay`).
    #[arg(long, value_name = "MS")]
    pub queue_delay_min_ms: Option<u64>,

    /// Upper bound artificial queue delay in milliseconds (implies `--queue-delay`).
    #[arg(long, value_name = "MS")]
    pub queue_delay_max_ms: Option<u64>,

    /// Deterministic scheduler seed for probes.
    #[arg(long, default_value_t = 0, value_name = "U64")]
    pub seed: u64,

    /// Target runtime (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,

    /// Target test or command to bisect across virtual time.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TARGET",
        help_heading = "Arguments"
    )]
    pub target: Vec<String>,
}

/// CLI arguments for `rewind sweep-queue-delay`.
#[derive(Clone, Debug, Args)]
pub struct QueueDelaySweepArgs {
    /// Lower bound artificial queue delay in milliseconds.
    #[arg(long, default_value_t = 0, value_name = "MS")]
    pub queue_delay_min_ms: u64,

    /// Upper bound artificial queue delay in milliseconds.
    #[arg(long, default_value_t = 5000, value_name = "MS")]
    pub queue_delay_max_ms: u64,

    /// Binary search stopping tolerance in milliseconds.
    #[arg(long, default_value_t = 1, value_name = "MS")]
    pub tolerance_ms: u64,

    /// Deterministic scheduler seed for probes.
    #[arg(long, default_value_t = 0, value_name = "U64")]
    pub seed: u64,

    /// Target runtime (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,

    /// Target test or command to sweep across queue-dispatch delays.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TARGET",
        help_heading = "Arguments"
    )]
    pub target: Vec<String>,
}

/// CLI arguments for `rewind sweep-env`.
#[derive(Clone, Debug, Args)]
pub struct SweepEnvArgs {
    /// Explicit `manifest.json` path to guide factor selection.
    #[arg(long, value_name = "PATH")]
    pub manifest: Option<PathBuf>,

    /// Sweep all standard environment factors regardless of manifest observations.
    #[arg(long)]
    pub all_factors: bool,

    /// Target runtime (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,

    /// Target test or command to sweep.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TARGET",
        help_heading = "Arguments"
    )]
    pub target: Vec<String>,
}

/// CLI arguments for `rewind replay-fork`.
#[derive(Clone, Debug, Args)]
pub struct ReplayForkArgs {
    /// Directory containing JUnit `TEST-*.xml` files from CI.
    #[arg(long, value_name = "DIR")]
    pub junit_xml_dir: PathBuf,

    /// Filter JUnit suites to a specific CI worker hostname.
    #[arg(long, value_name = "HOST")]
    pub hostname: Option<String>,

    /// Reconstruct and print the execution order without launching a JVM run.
    #[arg(long)]
    pub dry_run: bool,

    /// Deterministic scheduler seed for single-JVM execution.
    #[arg(long, default_value_t = 0, value_name = "U64")]
    pub seed: u64,

    /// Concurrency scheduling strategy.
    #[arg(long, value_enum, default_value_t = CliStrategy::Pct)]
    pub strategy: CliStrategy,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,
}

/// CLI arguments for `rewind cluster`.
#[derive(Clone, Debug, Args)]
pub struct ClusterArgs {
    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Filter runs whose target contains this substring.
    #[arg(long, value_name = "SUBSTR")]
    pub target: Option<String>,

    /// Maximum number of runs to inspect (0 = unlimited).
    #[arg(long, default_value_t = 200, value_name = "N")]
    pub limit: usize,

    /// Restrict clustering to specific run IDs or prefixes.
    #[arg(long = "run-id", value_name = "ID")]
    pub run_id: Vec<String>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

/// CLI arguments for `rewind scan`.
#[derive(Clone, Debug, Args)]
pub struct ScanArgs {
    /// Root directory to scan for static flakiness smells.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Maximum number of findings to display (0 = unlimited).
    #[arg(long, default_value_t = 50, value_name = "N")]
    pub limit: usize,

    /// Also show and rank `low` findings (production-only clock/locale/sleep/random smells no
    /// scanned test reaches, volatile singletons, port constants). JSON always carries them.
    #[arg(long)]
    pub include_low: bool,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

/// CLI arguments for `rewind audit-blindspots`.
#[derive(Clone, Debug, Args)]
pub struct AuditBlindspotsArgs {
    /// Path to an existing `manifest.json` file.
    #[arg(long, value_name = "PATH")]
    pub manifest: Option<PathBuf>,

    /// Path to a recorded syscall trace (`strace`, `dtruss`, `fs_usage`, or path list).
    #[arg(long, value_name = "PATH")]
    pub syscall_log: Option<PathBuf>,

    /// Project root used to relativize opened file paths.
    #[arg(long, value_name = "PATH")]
    pub project_root: Option<PathBuf>,

    /// Include standard OS/runtime library opens in blind-spot output.
    #[arg(long)]
    pub include_runtime_libs: bool,

    /// Target runtime (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,

    /// Target test or command to run and audit when `--syscall-log` is omitted.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TARGET",
        help_heading = "Arguments"
    )]
    pub target: Vec<String>,
}

fn unmanaged_block_ms_from_env() -> u64 {
    std::env::var("REWIND_UNMANAGED_BLOCK_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(2000)
}

pub(crate) fn build_check_args(
    target: Vec<String>,
    store: Option<PathBuf>,
    seed: u64,
    strategy: CliStrategy,
    max_steps: u64,
    timeout_virtual: String,
) -> CheckArgs {
    CheckArgs {
        seeds: 1,
        seed,
        strategy,
        depth: 3,
        max_preemptions: 2,
        max_steps,
        timeout_virtual,
        wall_timeout: None,
        granularity: CliGranularity::Full,
        keep_passing: 1,
        jobs: Some(1),
        debug: false,
        store,
        json: false,
        junit_xml: None,
        no_analyze: true,
        no_cache: true,
        replay_failures_first: Some(false),
        detect_external_io: false,
        fail_on_external_io: false,
        fault_inject: Vec::new(),
        all_deterministic: false,
        port_isolation: false,
        port_range_base: None,
        port_range_size: None,
        netns: false,
        no_warm_pool: false,
        perturbations: PerturbationArgs::default(),
        target,
    }
}

pub(crate) fn build_run_request_from_ctx(
    ctx: ResolvedRunContext,
    strategy: StrategyKind,
    seed: u64,
    max_steps: u64,
    timeout_virtual_ns: u64,
    no_cache: bool,
) -> (Box<dyn WorkerAdapter>, RunRequest) {
    let virtual_cpus = if ctx.virtual_cpus == 0 {
        DEFAULT_VIRTUAL_CPUS
    } else {
        ctx.virtual_cpus
    };
    let timezone = if ctx.timezone.is_empty() {
        DEFAULT_TIMEZONE.to_string()
    } else {
        ctx.timezone
    };
    let locale = if ctx.locale.is_empty() {
        DEFAULT_LOCALE.to_string()
    } else {
        ctx.locale
    };

    let req = RunRequest {
        runtime: ctx.runtime,
        target: ctx.target,
        mode: RunMode::Check,
        strategy,
        seed,
        depth: 3,
        max_steps,
        timeout_virtual_ns,
        debug: false,
        inputs_hash: ctx.inputs_hash,
        runtime_version: ctx.runtime_version,
        unmanaged_block_ms: unmanaged_block_ms_from_env(),
        target_kind: ctx.target_kind,
        preempt_on: ctx.preempt_on,
        detect_external_io: false,
        fail_on_external_io: false,
        fault_inject: Vec::new(),
        granularity: CliGranularity::Full.as_str().to_string(),
        virtual_cpus,
        timezone,
        locale,
        perturbations: ctx.perturbations,
        pct_horizon: None,
        conflict_sites: Vec::new(),
        first_concurrent_step: None,
        last_concurrent_step: None,
        pass_fast: false,
        no_cache,
        wall_timeout_ms: rewind_core::runner::wall_timeout_ms_from_env(),
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: false,
        port_range_base: None,
        port_range_size: None,
        netns: false,
        snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
        no_warm_pool: false,
    };

    (ctx.adapter, req)
}

struct TargetExecutionSetup {
    store: RunStore,
    store_dir: PathBuf,
    adapter: Box<dyn WorkerAdapter>,
    req: RunRequest,
}

fn resolve_target_execution(
    runtime_choice: RuntimeChoice,
    target: Vec<String>,
    store_arg: Option<&Path>,
    seed: u64,
    strategy: CliStrategy,
    max_steps: u64,
    timeout_virtual: &str,
    jvm: &JvmCliExtra,
    python: &PythonCliExtra,
) -> Result<TargetExecutionSetup> {
    rewind_cli_common::cli::validate_cli_strategy(strategy, None)?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let runtime = infer_check_runtime(runtime_choice, &target, jvm, python, &cwd);
    let check_args = build_check_args(
        target,
        store_arg.map(Path::to_path_buf),
        seed,
        strategy,
        max_steps,
        timeout_virtual.to_string(),
    );
    let timeout_virtual_ns = parse_duration_ns(&check_args.timeout_virtual)?;

    let ctx = match runtime {
        RuntimeKind::Jvm => {
            let backend = JvmBackend { extra: jvm.clone() };
            backend.resolve_for_check(&check_args, timeout_virtual_ns)?
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: python.clone(),
            };
            backend.resolve_for_check(&check_args, timeout_virtual_ns)?
        }
    };

    let store_dir = resolve_store_dir(store_arg);
    let store = RunStore::new(store_dir.clone());
    let (adapter, req) = build_run_request_from_ctx(
        ctx,
        strategy.into(),
        seed,
        max_steps,
        timeout_virtual_ns,
        true,
    );

    Ok(TargetExecutionSetup {
        store,
        store_dir,
        adapter,
        req,
    })
}

fn write_json_with_next(out: &mut impl Write, val: Value, next: Vec<String>) -> Result<()> {
    let wrapped = attach_next_json(val, next);
    write_line_ignoring_broken_pipe(out, format_args!("{}", serde_json::to_string_pretty(&wrapped)?))?;
    flush_ignoring_broken_pipe(out)
}

// ============================================================================
// 1. rewind confirm
// ============================================================================

fn build_confirm_next_pointers(report: &ConfirmReport, store: Option<&Path>) -> Vec<String> {
    let sflag = store_flag(store);
    let focus_id = report
        .failing_run_ids
        .first()
        .map(String::as_str)
        .unwrap_or(report.parent_run_id.as_str());
    vec![
        format!("rewind replay {focus_id}{sflag}"),
        format!("rewind where {focus_id}{sflag}"),
        format!("rewind minimize {focus_id}{sflag}"),
    ]
}

fn write_confirm_output(
    report: &ConfirmReport,
    store_dir: &Path,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = serde_json::to_value(report)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(store_dir.to_string_lossy().into_owned()),
            );
        }
        return write_json_with_next(out, val, next.to_vec());
    }

    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "confirm {}: {} candidate(s) ({} confirmed, {} benign, {} total attempts)",
            report.parent_run_id,
            report.total_candidates,
            report.confirmed_count,
            report.benign_count,
            report.total_attempts
        ),
    )?;

    for entry in &report.candidates {
        if !keep {
            break;
        }
        let status_label = match entry.status {
            ConfirmStatus::Confirmed => "confirmed",
            ConfirmStatus::Benign => "benign",
        };
        let fail_suffix = match &entry.failing_run_id {
            Some(fid) => {
                let msg = entry
                    .failure_message
                    .as_deref()
                    .and_then(|m| m.lines().next())
                    .unwrap_or("");
                if msg.is_empty() {
                    format!(" failing_run_id={fid}")
                } else {
                    format!(" failing_run_id={fid} ({msg})")
                }
            }
            None => String::new(),
        };
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "  [{status_label}] {} (a<b={}, b<a={}, attempts={}){}",
                entry.candidate.id,
                entry.observed_a_before_b,
                entry.observed_b_before_a,
                entry.attempts,
                fail_suffix
            ),
        )?;
    }

    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind confirm`.
pub fn handle_confirm(args: &ConfirmArgs) -> Result<i32> {
    if args.attempts == 0 {
        bail!("confirm requires --attempts >= 1");
    }
    let (store, parent, parent_dir, store_dir) =
        resolve_store_for_run(&args.run_id, args.store.as_deref(), None)?;
    let runtime = match args.runtime {
        RuntimeChoice::Auto => parent.runtime,
        RuntimeChoice::Jvm => RuntimeKind::Jvm,
        RuntimeChoice::Python => RuntimeKind::Python,
    };

    let (adapter, _, _) = match runtime {
        RuntimeKind::Jvm => {
            let backend = JvmBackend {
                extra: args.jvm.clone(),
            };
            backend.resolve_for_existing(&parent)?
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: args.python.clone(),
            };
            backend.resolve_for_existing(&parent)?
        }
    };

    let report = execute_confirm(&store, adapter.as_ref(), &parent, &parent_dir, args.attempts)?;
    let next = build_confirm_next_pointers(&report, args.store.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_confirm_output(&report, &store_dir, &next, args.json, &mut out)?;
    Ok(if report.confirmed_count > 0 { 1 } else { 0 })
}

// ============================================================================
// 2. rewind sleep-sweep
// ============================================================================

fn build_sleep_sweep_next_pointers(
    report: &SleepSweepReport,
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    let mut next = Vec::new();
    for probe in &report.probes {
        if probe.flipped || !probe.status.is_pass() {
            next.push(format!(
                "rewind where {} --step {}{sflag}",
                probe.run_id, probe.site.step
            ));
            if next.len() >= 3 {
                break;
            }
        }
    }
    if next.is_empty() {
        next.push(format!("rewind where {}{sflag}", report.baseline_run_id));
    }
    next
}

fn write_sleep_sweep_output(
    report: &SleepSweepReport,
    store_dir: &Path,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = serde_json::to_value(report)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(store_dir.to_string_lossy().into_owned()),
            );
        }
        return write_json_with_next(out, val, next.to_vec());
    }

    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "sleep-sweep: baseline={} status={} discovered_sites={} probes={} flipping_sites={}",
            report.baseline_run_id,
            report.baseline_status,
            report.discovered_sites.len(),
            report.probes.len(),
            report.flipping_sites.len()
        ),
    )?;
    if keep && (report.perturbation_induced_flips > 0 || report.original_race_flips > 0) {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "sleep-sweep flips: original_race_flips={} perturbation_induced_flips={}",
                report.original_race_flips, report.perturbation_induced_flips
            ),
        )?;
    }
    if keep && (report.signature_matched_runs > 0 || report.unmatched_failures > 0) {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "signature: matched={} unmatched_failures={}",
                report.signature_matched_runs, report.unmatched_failures
            ),
        )?;
    }

    if keep && !report.discovered_sites.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("discovered sleep sites ({}):", report.discovered_sites.len()),
        )?;
        for site in &report.discovered_sites {
            if !keep {
                break;
            }
            let loc = if site.loc.is_empty() {
                "<unknown>"
            } else {
                &site.loc
            };
            let delta = site
                .delta_ns
                .map(|ns| format!(" delta_ns={ns}"))
                .unwrap_or_default();
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  site {loc} (step={}, tid={}, op={}{delta})",
                    site.step, site.tid, site.op
                ),
            )?;
        }
    }

    if keep && !report.probes.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("probes ({}):", report.probes.len()),
        )?;
        for probe in &report.probes {
            if !keep {
                break;
            }
            let loc = if probe.site.loc.is_empty() {
                "<unknown>"
            } else {
                &probe.site.loc
            };
            let mut annotations = Vec::new();
            if probe.perturbation_induced == Some(true) {
                let kind = probe.perturbation_kind.as_deref().unwrap_or("unknown");
                annotations.push(format!("[perturbation:{kind}]"));
            }
            if let Some(matched) = probe.signature_matched {
                annotations.push(format!(
                    "[signature:{}]",
                    if matched { "matched" } else { "unmatched" }
                ));
            }
            if let Some(margin_ns) = probe.timing_margin_ns {
                annotations.push(format!("[timing_margin margin_ns={margin_ns}]"));
            }
            let suffix = if annotations.is_empty() {
                String::new()
            } else {
                format!(" {}", annotations.join(" "))
            };
            let origin = match probe.seed {
                Some(seed) => format!("full run, seed={seed}"),
                None => format!("fork_step={}", probe.fork_from_step),
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  probe [{}] @ {loc} ({origin}): run={} status={} flipped={}{suffix}",
                    probe.mode, probe.run_id, probe.status, probe.flipped
                ),
            )?;
        }
    }

    if keep && !report.flipping_sites.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("flipping sites ({}):", report.flipping_sites.len()),
        )?;
        for site in &report.flipping_sites {
            if !keep {
                break;
            }
            let loc = if site.loc.is_empty() {
                "<unknown>"
            } else {
                &site.loc
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("  flipping: {loc} (op={}, step={})", site.op, site.step),
            )?;
        }
    }

    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind sleep-sweep`.
pub fn handle_sleep_sweep(args: &SleepSweepArgs) -> Result<i32> {
    let setup = resolve_target_execution(
        args.runtime,
        args.target.clone(),
        args.store.as_deref(),
        0,
        CliStrategy::Pct,
        args.max_steps,
        &args.timeout_virtual,
        &args.jvm,
        &args.python,
    )?;

    let expected_sig = crate::commands::load_expected_signature(
        &args.expected_signature,
        args.signature_file.as_deref(),
    )?;
    let report = execute_sleep_sweep_with_signature(
        &setup.store,
        setup.adapter.as_ref(),
        &setup.req,
        expected_sig.as_ref(),
    )?;
    let next = build_sleep_sweep_next_pointers(&report, args.store.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_sleep_sweep_output(&report, &setup.store_dir, &next, args.json, &mut out)?;
    Ok(
        if !report.flipping_sites.is_empty()
            || report.baseline_status != rewind_core::schema::RunStatus::Pass
        {
            1
        } else {
            0
        },
    )
}

// ============================================================================
// 3. rewind bisect-time
// ============================================================================

fn build_bisect_time_next_pointers(
    report: &BisectTimeReport,
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    if let Some(ref run_id) = report.first_fail_run_id {
        vec![
            format!("rewind where {run_id}{sflag}"),
            format!("rewind replay {run_id}{sflag}"),
        ]
    } else if let Some(preset) = report.preset_results.iter().find(|p| !p.passed) {
        vec![
            format!("rewind where {}{sflag}", preset.run_id),
            format!("rewind replay {}{sflag}", preset.run_id),
        ]
    } else {
        vec![format!("rewind ls{sflag}")]
    }
}

fn bisect_time_verdict_label(verdict: BisectVerdict) -> &'static str {
    match verdict {
        BisectVerdict::Inconclusive => "inconclusive",
        BisectVerdict::TransitionFound => "transition_found",
        BisectVerdict::AllPassed => "all_passed",
        BisectVerdict::AllFailed => "all_failed",
    }
}

fn bisect_time_exit_code(verdict: BisectVerdict) -> i32 {
    match verdict {
        BisectVerdict::AllPassed => 0,
        BisectVerdict::TransitionFound | BisectVerdict::AllFailed => 1,
        BisectVerdict::Inconclusive => 2,
    }
}

fn write_bisect_time_output(
    report: &BisectTimeReport,
    store_dir: &Path,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = serde_json::to_value(report)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(store_dir.to_string_lossy().into_owned()),
            );
        }
        return write_json_with_next(out, val, next.to_vec());
    }

    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "bisect-time: range=[{} .. {}] verdict={} from_status={} to_status={} transition_found={} probes={}",
            format_epoch_utc(report.from_epoch_ms),
            format_epoch_utc(report.to_epoch_ms),
            bisect_time_verdict_label(report.verdict),
            report.from_status,
            report.to_status,
            report.transition_found,
            report.probes_executed
        ),
    )?;

    if keep {
        if let Some(reason) = report.inconclusive_reason.as_deref() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("  inconclusive_reason: {reason}"),
            )?;
        }
    }

    if keep {
        if let (Some(ms), Some(utc)) = (report.last_pass_epoch_ms, &report.last_pass_utc) {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("  last_pass: {utc} ({ms}ms)"),
            )?;
        }
    }
    if keep {
        if let (Some(ms), Some(utc)) = (report.first_fail_epoch_ms, &report.first_fail_utc) {
            let run_suffix = report
                .first_fail_run_id
                .as_deref()
                .map(|id| format!(" first_fail_run_id={id}"))
                .unwrap_or_default();
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("  first_fail: {utc} ({ms}ms){run_suffix}"),
            )?;
        }
    }

    if keep && !report.preset_results.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("preset probes ({}):", report.preset_results.len()),
        )?;
        for preset in &report.preset_results {
            if !keep {
                break;
            }
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  preset {}: {} ({}ms) status={} run_id={}",
                    preset.preset,
                    preset.epoch_utc,
                    preset.epoch_ms,
                    preset.status,
                    preset.run_id
                ),
            )?;
        }
    }

    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

fn build_queue_delay_next_pointers(
    report: &QueueDelayBisectReport,
    req: &RunRequest,
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    let mut next = Vec::new();
    if let Some(ref run_id) = report
        .first_fail_run_id
        .as_ref()
        .or(report.flip_run_id.as_ref())
    {
        next.push(format!("rewind where {run_id}{sflag}"));
        if let Some(delay_ms) = report
            .first_fail_delay_ms
            .or(report.smallest_flip_delay_ms)
        {
            let junit_flag = if req.runtime == RuntimeKind::Jvm && req.target_kind == "junit" {
                " --junit"
            } else {
                ""
            };
            let target_suffix = if req.target.trim().is_empty() {
                String::new()
            } else {
                format!(" -- {}", shell_quote_arg(&req.target))
            };
            next.push(format!(
                "rewind check --queue-delay-max-ms {delay_ms} --runtime {}{junit_flag}{sflag}{target_suffix}",
                req.runtime
            ));
        }
        next.push(format!("rewind replay {run_id}{sflag}"));
    } else {
        next.push(format!("rewind ls{sflag}"));
    }
    next
}

fn write_queue_delay_output(
    report: &QueueDelayBisectReport,
    store_dir: &Path,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = serde_json::to_value(report)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(store_dir.to_string_lossy().into_owned()),
            );
        }
        return write_json_with_next(out, val, next.to_vec());
    }

    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "sweep-queue-delay: range=[{}ms .. {}ms] min_status={} max_status={} transition_found={} probes={}",
            report.min_delay_ms,
            report.max_delay_ms,
            report.min_status,
            report.max_status,
            report.transition_found,
            report.probes_executed
        ),
    )?;
    if keep {
        if let Some(ms) = report.last_pass_delay_ms {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("  last_pass: {ms}ms"),
            )?;
        }
    }
    if keep {
        if let Some(ms) = report.first_fail_delay_ms {
            let run_suffix = report
                .first_fail_run_id
                .as_deref()
                .map(|id| format!(" first_fail_run_id={id}"))
                .unwrap_or_default();
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("  first_fail: {ms}ms{run_suffix}"),
            )?;
        }
    }
    if keep {
        if let Some(ms) = report.smallest_flip_delay_ms {
            let flip_suffix = report
                .flip_run_id
                .as_deref()
                .map(|id| format!(" flip_run_id={id}"))
                .unwrap_or_default();
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("  smallest_flip: {ms}ms{flip_suffix}"),
            )?;
        }
    }
    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind sweep-queue-delay`.
pub fn handle_queue_delay_sweep(args: &QueueDelaySweepArgs) -> Result<i32> {
    let setup = resolve_target_execution(
        args.runtime,
        args.target.clone(),
        args.store.as_deref(),
        args.seed,
        CliStrategy::Pct,
        100_000,
        "30s",
        &args.jvm,
        &args.python,
    )?;

    let cfg = QueueDelayBisectConfig {
        min_delay_ms: args.queue_delay_min_ms,
        max_delay_ms: args.queue_delay_max_ms,
        tolerance_ms: args.tolerance_ms.max(1),
    };
    let report = execute_queue_delay_bisect(&setup.store, setup.adapter.as_ref(), &setup.req, &cfg)?;
    let next = build_queue_delay_next_pointers(&report, &setup.req, args.store.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_queue_delay_output(&report, &setup.store_dir, &next, args.json, &mut out)?;
    Ok(
        if report.transition_found || !report.min_status.is_pass() || !report.max_status.is_pass() {
            1
        } else {
            0
        },
    )
}

/// CLI handler for `rewind bisect-time`.
pub fn handle_bisect_time(args: &BisectTimeArgs) -> Result<i32> {
    if args.queue_delay
        || args.queue_delay_min_ms.is_some()
        || args.queue_delay_max_ms.is_some()
    {
        let tol = match args.tolerance_ms {
            Some(v) if v < 0 => bail!("tolerance-ms must be >= 0"),
            Some(v) => (v as u64).max(1),
            None => 1,
        };
        let sweep_args = QueueDelaySweepArgs {
            queue_delay_min_ms: args.queue_delay_min_ms.unwrap_or(0),
            queue_delay_max_ms: args.queue_delay_max_ms.unwrap_or(5_000),
            tolerance_ms: tol,
            seed: args.seed,
            runtime: args.runtime,
            store: args.store.clone(),
            json: args.json,
            jvm: args.jvm.clone(),
            python: args.python.clone(),
            target: args.target.clone(),
        };
        return handle_queue_delay_sweep(&sweep_args);
    }

    let from_epoch_ms = parse_epoch_millis(&args.from_epoch)?;
    let to_epoch_ms = parse_epoch_millis(&args.to_epoch)?;
    let setup = resolve_target_execution(
        args.runtime,
        args.target.clone(),
        args.store.as_deref(),
        args.seed,
        CliStrategy::Pct,
        100_000,
        "30s",
        &args.jvm,
        &args.python,
    )?;

    let cfg = BisectTimeConfig {
        from_epoch_ms,
        to_epoch_ms,
        tolerance_ms: args.tolerance_ms.unwrap_or(1000),
        probe_presets: args.probe_presets,
        presets: Vec::new(),
    };
    let report = execute_bisect_time(&setup.store, setup.adapter.as_ref(), &setup.req, &cfg)?;
    let next = build_bisect_time_next_pointers(&report, args.store.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_bisect_time_output(&report, &setup.store_dir, &next, args.json, &mut out)?;
    Ok(bisect_time_exit_code(report.verdict))
}

// ============================================================================
// 4. rewind sweep-env
// ============================================================================

fn build_sweep_env_next_pointers(report: &SweepEnvReport, store: Option<&Path>) -> Vec<String> {
    let sflag = store_flag(store);
    let mut next = Vec::new();
    for flip in &report.flipping_factors {
        next.push(format!("rewind where {}{sflag}", flip.run_id));
        if next.len() >= 2 {
            break;
        }
    }
    if let Some(first_flip) = report.flipping_factors.first() {
        next.push(format!("rewind replay {}{sflag}", first_flip.run_id));
    } else {
        next.push(format!("rewind where {}{sflag}", report.baseline_run_id));
    }
    next
}

fn write_sweep_env_output(
    report: &SweepEnvReport,
    store_dir: &Path,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = serde_json::to_value(report)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(store_dir.to_string_lossy().into_owned()),
            );
        }
        return write_json_with_next(out, val, next.to_vec());
    }

    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "sweep-env: baseline={} status={} manifest_found={} tested={} flipping={}",
            report.baseline_run_id,
            report.baseline_status,
            report.manifest_used,
            report.factors_tested.len(),
            report.flipping_factors.len()
        ),
    )?;

    if keep && !report.factors_tested.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("tested factors ({}):", report.factors_tested.len()),
        )?;
        for entry in &report.factors_tested {
            if !keep {
                break;
            }
            let val_disp = if entry.value.is_empty() {
                "<empty>"
            } else {
                &entry.value
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  {}={val_disp} (manifest_observed={}): run={} status={} flipped={}",
                    entry.factor,
                    entry.observed_in_manifest,
                    entry.run_id,
                    entry.status,
                    entry.flipped
                ),
            )?;
        }
    }

    if keep && !report.flipping_factors.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("flipping factors ({}):", report.flipping_factors.len()),
        )?;
        for entry in &report.flipping_factors {
            if !keep {
                break;
            }
            let val_disp = if entry.value.is_empty() {
                "<empty>"
            } else {
                &entry.value
            };
            let msg = entry
                .failure_message
                .as_deref()
                .and_then(|m| m.lines().next())
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  flipping: {}={val_disp} run={} status={}{msg}",
                    entry.factor, entry.run_id, entry.status
                ),
            )?;
        }
    }

    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind sweep-env`.
pub fn handle_sweep_env(args: &SweepEnvArgs) -> Result<i32> {
    let setup = resolve_target_execution(
        args.runtime,
        args.target.clone(),
        args.store.as_deref(),
        0,
        CliStrategy::Pct,
        100_000,
        "30s",
        &args.jvm,
        &args.python,
    )?;

    let report = execute_sweep_env(
        &setup.store,
        setup.adapter.as_ref(),
        &setup.req,
        args.manifest.as_deref(),
        args.all_factors,
    )?;
    let next = build_sweep_env_next_pointers(&report, args.store.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_sweep_env_output(&report, &setup.store_dir, &next, args.json, &mut out)?;
    Ok(if !report.flipping_factors.is_empty() {
        1
    } else {
        0
    })
}

// ============================================================================
// 5. rewind replay-fork
// ============================================================================

fn build_replay_fork_next_pointers(
    plan: &ReplayForkPlan,
    executed: Option<&RunRecord>,
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    let mut next = Vec::new();
    if let Some(rec) = executed {
        next.push(format!("rewind where {}{sflag}", rec.run_id));
    }
    if !plan.ordered_classes.is_empty() {
        let quoted: Vec<String> = plan
            .ordered_classes
            .iter()
            .map(|c| shell_quote_arg(c))
            .collect();
        next.push(format!(
            "rewind bisect-order --runtime jvm --junit{sflag} -- {}",
            quoted.join(" ")
        ));
    }
    if let Some(target) = plan
        .failing_classes
        .first()
        .or_else(|| plan.ordered_classes.first())
    {
        next.push(format!(
            "rewind check --runtime jvm --junit{sflag} -- {}",
            shell_quote_arg(target)
        ));
    }
    if next.is_empty() {
        next.push(format!("rewind ls{sflag}"));
    }
    next
}

fn write_replay_fork_output(
    plan: &ReplayForkPlan,
    executed: Option<&RunRecord>,
    dry_run: bool,
    store_dir: Option<&Path>,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = json!({
            "plan": plan,
            "dryRun": dry_run,
            "run": executed,
        });
        if let (Some(obj), Some(dir)) = (val.as_object_mut(), store_dir) {
            obj.insert(
                "storeDir".to_string(),
                Value::String(dir.to_string_lossy().into_owned()),
            );
        }
        return write_json_with_next(out, val, next.to_vec());
    }

    let host_disp = plan.selected_hostname.as_deref().unwrap_or("<all>");
    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "replay-fork: xml_dir={} hostname={host_disp} classes={} failing_classes={} dry_run={dry_run}",
            plan.xml_dir,
            plan.ordered_classes.len(),
            plan.failing_classes.len()
        ),
    )?;

    if keep && !plan.available_hostnames.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("available hostnames: {}", plan.available_hostnames.join(", ")),
        )?;
    }

    if keep && !plan.ordered_classes.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("reconstructed order ({}):", plan.ordered_classes.len()),
        )?;
        for (idx, cls) in plan.ordered_classes.iter().enumerate() {
            if !keep {
                break;
            }
            let fail_marker = if plan.failing_classes.contains(cls) {
                " [FAILED IN XML]"
            } else {
                ""
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("  {:>2}. {cls}{fail_marker}", idx + 1),
            )?;
        }
    }

    if keep {
        if let Some(rec) = executed {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "run {}: status={} seed={} steps={} events={}",
                    rec.run_id, rec.status, rec.seed, rec.steps, rec.event_count
                ),
            )?;
            if keep {
                if let Some(failure) = &rec.failure {
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("failure [{}]: {}", failure.kind, failure.message),
                    )?;
                }
            }
        }
    }

    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind replay-fork`.
pub fn handle_replay_fork(args: &ReplayForkArgs) -> Result<i32> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    handle_replay_fork_to_writer(args, &mut out)
}

fn handle_replay_fork_to_writer(args: &ReplayForkArgs, out: &mut impl Write) -> Result<i32> {
    rewind_cli_common::cli::validate_cli_strategy(args.strategy, None)?;
    let plan = reconstruct_junit_execution_order(&args.junit_xml_dir, args.hostname.as_deref())?;

    let (executed, store_dir) = if args.dry_run {
        (None, None)
    } else {
        if plan.ordered_classes.is_empty() {
            bail!(
                "no JUnit test suites found in {}",
                args.junit_xml_dir.display()
            );
        }
        let mut jvm_extra = args.jvm.clone();
        jvm_extra.junit = true;
        let check_args = build_check_args(
            plan.ordered_classes.clone(),
            args.store.clone(),
            args.seed,
            args.strategy,
            100_000,
            "30s".to_string(),
        );
        let timeout_virtual_ns = parse_duration_ns(&check_args.timeout_virtual)?;
        let backend = JvmBackend { extra: jvm_extra };
        let ctx = backend.resolve_for_check(&check_args, timeout_virtual_ns)?;
        let (adapter, mut req) = build_run_request_from_ctx(
            ctx,
            args.strategy.into(),
            args.seed,
            100_000,
            timeout_virtual_ns,
            false,
        );
        req.mode = RunMode::Check;

        let store_dir = resolve_store_dir(args.store.as_deref());
        let store = RunStore::new(store_dir.clone());
        let rec = execute_single_run(&store, adapter.as_ref(), &req)?;
        (Some(rec), Some(store_dir))
    };

    let next = build_replay_fork_next_pointers(&plan, executed.as_ref(), args.store.as_deref());
    write_replay_fork_output(
        &plan,
        executed.as_ref(),
        args.dry_run,
        store_dir.as_deref(),
        &next,
        args.json,
        out,
    )?;

    Ok(if executed.as_ref().is_some_and(|r| !r.status.is_pass()) {
        1
    } else {
        0
    })
}

// ============================================================================
// 6. rewind cluster
// ============================================================================

fn build_cluster_next_pointers(
    report: &ClusterReport,
    records: &[RunRecord],
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    if let Some(first_id) = report
        .clusters
        .first()
        .and_then(|c| c.run_ids.first())
        .map(String::as_str)
        .filter(|id| {
            records
                .iter()
                .find(|r| r.run_id == *id)
                .is_none_or(|r| !r.status.is_harness_error())
        })
    {
        vec![
            format!("rewind where {first_id}{sflag}"),
            format!("rewind confirm {first_id}{sflag}"),
            format!("rewind minimize {first_id}{sflag}"),
        ]
    } else if let Some(first_non_harness) = records
        .iter()
        .find(|r| !r.status.is_harness_error() && !r.status.is_pass())
        .or_else(|| records.iter().find(|r| !r.status.is_harness_error()))
    {
        vec![format!("rewind where {}{sflag}", first_non_harness.run_id)]
    } else if let Some(harness_rec) = records.iter().find(|r| r.status.is_harness_error()) {
        vec![
            format!("rewind triage --run-id {}{sflag}", harness_rec.run_id),
            format!("rewind ls --status harness_error{sflag}"),
        ]
    } else {
        vec![format!("rewind ls{sflag}")]
    }
}

fn write_cluster_output(
    report: &ClusterReport,
    store_dir: &Path,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = serde_json::to_value(report)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(store_dir.to_string_lossy().into_owned()),
            );
        }
        return write_json_with_next(out, val, next.to_vec());
    }

    let mut invalid_notes = Vec::new();
    if report.harness_errors > 0 {
        invalid_notes.push(format!("harness_errors={}", report.harness_errors));
    }
    if report.outcome_breakdown.instrumentation_abort > 0 {
        invalid_notes.push(format!(
            "instrumentation_aborts={}",
            report.outcome_breakdown.instrumentation_abort
        ));
    }
    if report.outcome_breakdown.environment_failure > 0 {
        invalid_notes.push(format!(
            "environment_failures={}",
            report.outcome_breakdown.environment_failure
        ));
    }
    if report.outcome_breakdown.target_not_reached > 0 {
        invalid_notes.push(format!(
            "target_not_reached={}",
            report.outcome_breakdown.target_not_reached
        ));
    }
    let invalid_suffix = if invalid_notes.is_empty() {
        String::new()
    } else {
        format!(", {}", invalid_notes.join(", "))
    };
    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "cluster: {} (total_runs={}, passing={}, failing={}{invalid_suffix})",
            report.summary, report.total_runs, report.passing_runs, report.failing_runs
        ),
    )?;

    for c in &report.clusters {
        if !keep {
            break;
        }
        let loc = if c.deciding_step_loc.is_empty() {
            "<unknown>"
        } else {
            &c.deciding_step_loc
        };
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "  {}: count={} exception={} deciding_loc={loc}",
                c.cluster_id, c.count, c.exception_type
            ),
        )?;
        if keep && !c.normalized_top_frames.is_empty() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("    frames: {}", c.normalized_top_frames.join(" | ")),
            )?;
        }
        if keep && !c.run_ids.is_empty() {
            let preview: Vec<&str> = c.run_ids.iter().take(5).map(String::as_str).collect();
            let more = if c.run_ids.len() > 5 {
                format!(" (+{} more)", c.run_ids.len() - 5)
            } else {
                String::new()
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("    runs: {}{more}", preview.join(", ")),
            )?;
        }
    }

    if keep && !report.ordering_predicates.is_empty() {
        let top_n = report.ordering_predicates.len().min(10);
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("top correlated ordering predicates ({top_n}):"),
        )?;
        for pred in report.ordering_predicates.iter().take(top_n) {
            if !keep {
                break;
            }
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  {} before {} (score={:.3}, p_ab={:.2}, p_ba={:.2}, support={})",
                    pred.site_a,
                    pred.site_b,
                    pred.score,
                    pred.p_fail_given_a_before_b,
                    pred.p_fail_given_b_before_a,
                    pred.support
                ),
            )?;
        }
    }

    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind cluster`.
pub fn handle_cluster(args: &ClusterArgs) -> Result<i32> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    handle_cluster_to_writer(args, &mut out)
}

fn handle_cluster_to_writer(args: &ClusterArgs, out: &mut impl Write) -> Result<i32> {
    let fetch_limit = if args.run_id.is_empty() {
        args.limit
    } else {
        0
    };
    let mut ls_res = list_runs_across_stores(
        args.store.as_deref(),
        None,
        None,
        args.target.as_deref(),
        fetch_limit,
    )?;

    if !args.run_id.is_empty() {
        ls_res.runs.retain(|rec| {
            args.run_id
                .iter()
                .any(|wanted| rec.run_id == *wanted || rec.run_id.starts_with(wanted))
        });
        if args.limit > 0 && ls_res.runs.len() > args.limit {
            ls_res.runs.truncate(args.limit);
        }
    }

    let store = RunStore::new(ls_res.primary_store_dir.clone());
    let deciding_locs = BTreeMap::new();
    let report = cluster_runs(&store, &ls_res.runs, &deciding_locs)?;
    let next = build_cluster_next_pointers(&report, &ls_res.runs, args.store.as_deref());

    write_cluster_output(&report, &ls_res.primary_store_dir, &next, args.json, out)?;
    Ok(0)
}

// ============================================================================
// 7. rewind scan
// ============================================================================

/// Perturbation flag that makes `rewind check` exercise a smell (`None` for `sleep`, which
/// has its own `rewind sleep-sweep`).
fn scan_kind_check_flag(kind: SmellKind) -> Option<&'static str> {
    match kind {
        SmellKind::Sleep => None,
        SmellKind::WallClock => Some("--clock-epoch midnight"),
        SmellKind::DefaultTimezone => Some("--tz-chaos"),
        SmellKind::DefaultLocale => Some("--locale-chaos"),
        SmellKind::ReflectionOrder => Some("--collection-shuffle"),
        SmellKind::StaticMutableCollection | SmellKind::MutableStaticField => {
            Some("--test-order-seed 1")
        }
        _ => Some("--all-deterministic"),
    }
}

fn build_scan_next_pointers(report: &ScanReport) -> Vec<String> {
    let mut next = Vec::new();
    for check in report.next_checks.iter().take(5) {
        let runtime = if check.runtime == "python" {
            "--runtime python"
        } else {
            // The classpath is auto-resolved inside a Gradle/Maven project.
            "--runtime jvm --junit"
        };
        let target = shell_quote_arg(&check.target);
        let mut flags: Vec<&str> = Vec::new();
        for flag in check.kinds.iter().filter_map(|k| scan_kind_check_flag(*k)) {
            if !flags.contains(&flag) {
                flags.push(flag);
            }
        }
        if !flags.is_empty() {
            next.push(format!(
                "rewind check {runtime} --seeds 50 {} -- {target}",
                flags.join(" ")
            ));
        }
        if check.kinds.contains(&SmellKind::Sleep) {
            next.push(format!("rewind sleep-sweep {runtime} -- {target}"));
        }
    }
    if next.is_empty() {
        if report.findings.iter().any(|f| f.is_low()) {
            next.push(format!(
                "rewind scan --dir {} --include-low",
                shell_quote_arg(&report.root)
            ));
        } else {
            next.push("rewind check --all-deterministic --seeds 50 -- <target>".to_string());
        }
    }
    next
}

fn write_scan_output(
    report: &ScanReport,
    limit: usize,
    include_low: bool,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    let total_findings = report.findings.len();
    // `low` findings are excluded from the text listing and from `--limit` ranking unless
    // `--include-low`; findings are already ranked by score, so lows sort last anyway.
    let ranked: Vec<&ScanFinding> = report
        .findings
        .iter()
        .filter(|f| include_low || !f.is_low())
        .collect();
    let low_hidden = total_findings - ranked.len();
    let shown: Vec<&ScanFinding> = if limit == 0 {
        ranked.clone()
    } else {
        ranked.iter().take(limit).copied().collect()
    };
    let truncated = ranked.len() > shown.len();

    if json_mode {
        // JSON always carries the low findings (after the ranked ones), with their severity.
        let mut json_findings = shown.clone();
        if !include_low {
            let lows = report.findings.iter().filter(|f| f.is_low());
            if limit == 0 {
                json_findings.extend(lows);
            } else {
                json_findings.extend(lows.take(limit));
            }
        }
        let val = json!({
            "root": report.root,
            "filesScanned": report.files_scanned,
            "totalFindings": total_findings,
            "truncated": truncated,
            "findings": json_findings,
            "countsByKind": report.counts_by_kind,
            "countsBySeverity": report.counts_by_severity,
            "nextTargets": report.next_targets,
            "nextChecks": report.next_checks,
        });
        return write_json_with_next(out, val, next.to_vec());
    }

    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "scan: root={} files_scanned={} total_findings={} shown={} low_hidden={}",
            report.root,
            report.files_scanned,
            total_findings,
            shown.len(),
            low_hidden
        ),
    )?;

    if keep && !report.counts_by_severity.is_empty() {
        let counts: Vec<String> = ["high", "medium", "low"]
            .iter()
            .map(|sev| format!("{sev}={}", report.counts_by_severity.get(*sev).unwrap_or(&0)))
            .collect();
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("severity: {}", counts.join(", ")),
        )?;
    }

    if keep && !report.counts_by_kind.is_empty() {
        let counts: Vec<String> = report
            .counts_by_kind
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("counts: {}", counts.join(", ")),
        )?;
    }

    for f in &shown {
        if !keep {
            break;
        }
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "  [{}] {} at {}:{} ({}) — {}",
                f.severity, f.kind, f.file, f.line, f.scope, f.message
            ),
        )?;
    }

    if keep && truncated {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "  ... ({} more finding(s); pass --limit 0 for all)",
                ranked.len() - shown.len()
            ),
        )?;
    }

    if keep && low_hidden > 0 {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "  ... ({low_hidden} low-severity finding(s) hidden; pass --include-low to list them)"
            ),
        )?;
    }

    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind scan`.
pub fn handle_scan(args: &ScanArgs) -> Result<i32> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    handle_scan_to_writer(args, &mut out)
}

fn handle_scan_to_writer(args: &ScanArgs, out: &mut impl Write) -> Result<i32> {
    let report = scan_directory(&args.dir)?;
    let next = build_scan_next_pointers(&report);
    write_scan_output(&report, args.limit, args.include_low, &next, args.json, out)?;
    Ok(0)
}

// ============================================================================
// 8. rewind audit-blindspots
// ============================================================================

fn blindspot_category_label(cat: BlindSpotCategory) -> &'static str {
    match cat {
        BlindSpotCategory::WorkspaceFile => "workspace_file",
        BlindSpotCategory::ConfigFile => "config_file",
        BlindSpotCategory::TempFile => "temp_file",
        BlindSpotCategory::ExternalFile => "external_file",
        BlindSpotCategory::RuntimeLibrary => "runtime_library",
        BlindSpotCategory::ManifestOnly => "manifest_only",
    }
}

fn build_audit_blindspots_next_pointers(
    report: &BlindSpotReport,
    baseline_run_id: Option<&str>,
    target: &[String],
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    let mut next = Vec::new();
    if let Some(run_id) = baseline_run_id {
        next.push(format!("rewind where {run_id}{sflag}"));
    }
    if !report.unobserved_native_opens.is_empty() && !target.is_empty() {
        let quoted: Vec<String> = target.iter().map(|t| shell_quote_arg(t)).collect();
        next.push(format!(
            "rewind check --hermetic-fs --fail-on-unhermetic-fs{sflag} -- {}",
            quoted.join(" ")
        ));
    }
    if !report.tracer_available {
        next.push(
            "rewind audit-blindspots --manifest <manifest.json> --syscall-log <trace.log>"
                .to_string(),
        );
    }
    if next.is_empty() {
        next.push(format!("rewind ls{sflag}"));
    }
    next
}

fn write_audit_blindspots_output(
    report: &BlindSpotReport,
    baseline_run_id: Option<&str>,
    manifest_note: Option<&str>,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = serde_json::to_value(report)?;
        if let Some(obj) = val.as_object_mut() {
            if let Some(id) = baseline_run_id {
                obj.insert("baselineRunId".to_string(), Value::String(id.to_string()));
            }
            if let Some(note) = manifest_note {
                obj.insert("manifestNote".to_string(), Value::String(note.to_string()));
            }
        }
        return write_json_with_next(out, val, next.to_vec());
    }

    let mut keep = if !report.tracer_available {
        write_line_ignoring_broken_pipe(out, format_args!("{}", report.format_human_summary()))?
    } else {
        write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "audit-blindspots: coverage={:.1}% (matched={}/{} filtered_os_opens, total_os_opens={}, manifest_files={}, unobserved={}, tracer_available={})",
                report.coverage_pct,
                report.matched_count,
                report.filtered_os_opens,
                report.total_os_opens,
                report.manifest_files_count,
                report.unobserved_native_opens.len(),
                report.tracer_available
            ),
        )?
    };

    if keep {
        if let Some(note) = manifest_note {
            keep = write_line_ignoring_broken_pipe(out, format_args!("note: {note}"))?;
        }
    }
    if keep {
        if let Some(note) = &report.tracer_note {
            keep = write_line_ignoring_broken_pipe(out, format_args!("tracer: {note}"))?;
        }
    }

    if keep && !report.unobserved_native_opens.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "unobserved native/JNI file opens ({}):",
                report.unobserved_native_opens.len()
            ),
        )?;
        for entry in &report.unobserved_native_opens {
            if !keep {
                break;
            }
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  [{}] {} — {}",
                    blindspot_category_label(entry.category),
                    entry.path,
                    entry.reason
                ),
            )?;
        }
    }

    if keep && !report.manifest_only.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("manifest-only files ({}):", report.manifest_only.len()),
        )?;
        for path in report.manifest_only.iter().take(20) {
            if !keep {
                break;
            }
            keep = write_line_ignoring_broken_pipe(out, format_args!("  {path}"))?;
        }
    }

    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind audit-blindspots`.
pub fn handle_audit_blindspots(args: &AuditBlindspotsArgs) -> Result<i32> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    handle_audit_blindspots_to_writer(args, &mut out)
}

fn handle_audit_blindspots_to_writer(
    args: &AuditBlindspotsArgs,
    out: &mut impl Write,
) -> Result<i32> {
    let (report, baseline_run_id, manifest_note) = match (
        args.manifest.as_deref(),
        args.syscall_log.as_deref(),
    ) {
        (Some(manifest_path), Some(syscall_log_path)) => {
            let report = audit_blindspots_from_files(
                manifest_path,
                syscall_log_path,
                args.project_root.as_deref(),
                args.include_runtime_libs,
            )?;
            (report, None, None)
        }
        _ if !args.target.is_empty() => {
            let setup = resolve_target_execution(
                args.runtime,
                args.target.clone(),
                args.store.as_deref(),
                0,
                CliStrategy::Pct,
                100_000,
                "30s",
                &args.jvm,
                &args.python,
            )?;

            let (manifest_path, run_dir, baseline_run_id, manifest_note) =
                if let Some(explicit_manifest) = args.manifest.as_deref() {
                    (explicit_manifest.to_path_buf(), setup.store_dir.clone(), None, None)
                } else {
                    let rec = execute_single_run(&setup.store, setup.adapter.as_ref(), &setup.req)?;
                    let rdir = setup.store_dir.join(&rec.run_id);
                    let mpath = rdir.join("manifest.json");
                    let note = if mpath.is_file() {
                        None
                    } else {
                        InputManifest::new().write_to_file(&mpath)?;
                        Some(format!(
                            "run {} did not emit manifest.json; comparing against empty manifest",
                            rec.run_id
                        ))
                    };
                    (mpath, rdir, Some(rec.run_id), note)
                };

            let report = if let Some(syscall_log_path) = args.syscall_log.as_deref() {
                audit_blindspots_from_files(
                    &manifest_path,
                    syscall_log_path,
                    args.project_root.as_deref(),
                    args.include_runtime_libs,
                )?
            } else {
                setup.store.ensure_root()?;
                let config_path = run_dir.join("config.json");
                let cmd = setup
                    .adapter
                    .build_command(&setup.req, &run_dir, &config_path)?;
                audit_blindspots_command(
                    &manifest_path,
                    &cmd.program,
                    &cmd.args,
                    args.project_root.as_deref(),
                    args.include_runtime_libs,
                )?
            };

            (report, baseline_run_id, manifest_note)
        }
        _ => {
            bail!("audit-blindspots requires either both --manifest and --syscall-log, or a <TARGET>")
        }
    };

    let next = build_audit_blindspots_next_pointers(
        &report,
        baseline_run_id.as_deref(),
        &args.target,
        args.store.as_deref(),
    );

    write_audit_blindspots_output(
        &report,
        baseline_run_id.as_deref(),
        manifest_note.as_deref(),
        &next,
        args.json,
        out,
    )?;

    Ok(if !report.unobserved_native_opens.is_empty() {
        1
    } else {
        0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::events::{compute_event_hash, serialize_events};
    use rewind_core::schema::{
        CanonicalEvent, EventKind, FailureInfo, LocationInfo, PerturbationConfig, RunStatus,
    };
    use std::fs;
    use tempfile::tempdir;

    fn make_ev(step: u64, tid: &str, kind: EventKind, loc: &str, res: &str) -> CanonicalEvent {
        CanonicalEvent {
            step,
            t: step * 10,
            tid: tid.to_string(),
            kind,
            op: "op".to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: String::new(),
        }
    }

    fn seed_run(
        store: &RunStore,
        run_id: &str,
        seed: u64,
        status: RunStatus,
        failure: Option<FailureInfo>,
        events: Vec<CanonicalEvent>,
    ) -> RunRecord {
        let (id, dir) = store.allocate_run_dir(run_id).unwrap();
        let bytes = serialize_events(&events).unwrap();
        let event_hash = compute_event_hash(&bytes);
        fs::write(dir.join("events.jsonl"), bytes).unwrap();
        let rec = RunRecord {
            format_version: 1,
            run_id: id,
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "com.example.FlakyTest#testRace".to_string(),
            command: vec!["java".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps: events.len() as u64,
            virtual_time_ns: 0,
            event_count: events.len() as u64,
            event_hash,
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
        store.write_run_record(&dir, &rec).unwrap();
        rec
    }

    #[test]
    fn handle_scan_text_and_json_emits_ranked_findings_and_next_pointers() {
        let dir = tempdir().unwrap();
        let test_dir = dir.path().join("src/test/java/com/acme");
        fs::create_dir_all(&test_dir).unwrap();
        fs::write(
            test_dir.join("TimerTest.java"),
            r#"package com.acme;
import java.util.Random;
public class TimerTest {
    private static int shared = 0;
    public void testIt() throws Exception {
        Thread.sleep(50);
        Random r = new Random();
    }
}
"#,
        )
        .unwrap();

        let text_args = ScanArgs {
            dir: dir.path().to_path_buf(),
            limit: 2,
            include_low: false,
            json: false,
        };
        let mut text_buf = Vec::new();
        let rc = handle_scan_to_writer(&text_args, &mut text_buf).unwrap();
        assert_eq!(rc, 0);
        let text_out = String::from_utf8(text_buf).unwrap();
        assert!(text_out.contains("scan: root="));
        assert!(text_out.contains("counts:"));
        assert!(text_out.contains("[high] sleep at"));
        assert!(text_out.contains("more finding(s)"));
        // Smell-matched, runnable pointers: static state -> test order, random -> deterministic
        // perturbations, sleep -> sleep-sweep; JVM targets run through JUnit.
        assert!(
            text_out.contains(
                "next: rewind check --runtime jvm --junit --seeds 50 --test-order-seed 1 --all-deterministic -- com.acme.TimerTest"
            ),
            "{text_out}"
        );
        assert!(text_out.contains("next: rewind sleep-sweep --runtime jvm --junit -- com.acme.TimerTest"));

        let json_args = ScanArgs {
            dir: dir.path().to_path_buf(),
            limit: 10,
            include_low: false,
            json: true,
        };
        let mut json_buf = Vec::new();
        assert_eq!(handle_scan_to_writer(&json_args, &mut json_buf).unwrap(), 0);
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed["totalFindings"], 3);
        assert_eq!(parsed["findings"].as_array().unwrap().len(), 3);
        assert!(parsed["countsByKind"]["sleep"].as_u64().unwrap() >= 1);
        assert_eq!(parsed["countsBySeverity"]["high"], 2);
        assert_eq!(parsed["findings"][0]["scope"], "test");
        assert_eq!(parsed["nextChecks"][0]["target"], "com.acme.TimerTest");
        let next = parsed["next"].as_array().unwrap();
        assert!(next[0]
            .as_str()
            .unwrap()
            .starts_with("rewind check --runtime jvm --junit --seeds 50 "));

        // Also exercise public `handle_scan` wrapper directly.
        assert_eq!(handle_scan(&json_args).unwrap(), 0);
    }

    #[test]
    fn handle_scan_emits_test_targets_for_library_and_main_files() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("prometheus_client")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(
            root.join("prometheus_client/metrics.py"),
            "import time\ntime.sleep(0.05)\n",
        )
        .unwrap();
        fs::write(
            root.join("tests/test_metrics.py"),
            "def test_metrics():\n    assert True\n",
        )
        .unwrap();

        fs::create_dir_all(root.join("src/main/java/com/acme")).unwrap();
        fs::create_dir_all(root.join("src/test/java/com/acme")).unwrap();
        fs::write(
            root.join("src/main/java/com/acme/Foo.java"),
            "package com.acme;\npublic class Foo {\n    void run() throws Exception { Thread.sleep(10); }\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/test/java/com/acme/FooTest.java"),
            "package com.acme;\npublic class FooTest {}\n",
        )
        .unwrap();

        let args = ScanArgs {
            dir: root.to_path_buf(),
            limit: 50,
            include_low: false,
            json: false,
        };
        let mut buf = Vec::new();
        assert_eq!(handle_scan_to_writer(&args, &mut buf).unwrap(), 0);
        let text = String::from_utf8(buf).unwrap();
        assert!(
            text.contains("next: rewind sleep-sweep --runtime python -- tests/test_metrics.py"),
            "unexpected scan output:\n{text}"
        );
        assert!(
            text.contains("next: rewind sleep-sweep --runtime jvm --junit -- com.acme.FooTest"),
            "unexpected scan output:\n{text}"
        );

        // Plain directory fallback emits `--runtime python` so `rewind check` selects Python cleanly.
        let dir_only = tempdir().unwrap();
        fs::create_dir_all(dir_only.path().join("src/pkg")).unwrap();
        fs::create_dir_all(dir_only.path().join("tests")).unwrap();
        fs::write(
            dir_only.path().join("src/pkg/worker.py"),
            "CACHE = {}\n",
        )
        .unwrap();
        let dir_args = ScanArgs {
            dir: dir_only.path().to_path_buf(),
            limit: 50,
            include_low: false,
            json: false,
        };
        let mut dir_buf = Vec::new();
        assert_eq!(handle_scan_to_writer(&dir_args, &mut dir_buf).unwrap(), 0);
        let dir_text = String::from_utf8(dir_buf).unwrap();
        assert!(
            dir_text.contains(
                "next: rewind check --runtime python --seeds 50 --test-order-seed 1 -- tests/"
            ),
            "unexpected dir fallback output:\n{dir_text}"
        );

        // A production-only sleep no scanned test reaches is `low`: hidden from text output by
        // default (with a hint), listed with `--include-low`, always present in JSON.
        let low_only = tempdir().unwrap();
        fs::create_dir_all(low_only.path().join("src/main/java/com/acme")).unwrap();
        fs::write(
            low_only.path().join("src/main/java/com/acme/Timer.java"),
            "package com.acme;\npublic class Timer {\n    void tick() throws Exception { Thread.sleep(10); }\n}\n",
        )
        .unwrap();
        let mut low_args = ScanArgs {
            dir: low_only.path().to_path_buf(),
            limit: 50,
            include_low: false,
            json: false,
        };
        let mut low_buf = Vec::new();
        assert_eq!(handle_scan_to_writer(&low_args, &mut low_buf).unwrap(), 0);
        let low_text = String::from_utf8(low_buf).unwrap();
        assert!(low_text.contains("low_hidden=1"), "{low_text}");
        assert!(!low_text.contains("[low] sleep"), "{low_text}");
        assert!(low_text.contains("--include-low"), "{low_text}");
        low_args.include_low = true;
        let mut low_buf = Vec::new();
        assert_eq!(handle_scan_to_writer(&low_args, &mut low_buf).unwrap(), 0);
        assert!(String::from_utf8(low_buf).unwrap().contains("[low] sleep at"));
        low_args.include_low = false;
        low_args.json = true;
        let mut low_buf = Vec::new();
        assert_eq!(handle_scan_to_writer(&low_args, &mut low_buf).unwrap(), 0);
        let parsed: Value = serde_json::from_slice(&low_buf).unwrap();
        assert_eq!(parsed["findings"][0]["severity"], "low");
    }

    #[test]
    fn handle_cluster_filters_run_ids_and_prints_summary_predicates_and_next() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("runs");
        let store = RunStore::new(store_path.clone());

        let fail_evs = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T1", EventKind::MemWrite, "Worker.java:20", "counter"),
            make_ev(2, "T0", EventKind::MemRead, "Worker.java:10", "counter"),
        ];
        let pass_evs = vec![
            make_ev(0, "T0", EventKind::RunStart, "", ""),
            make_ev(1, "T0", EventKind::MemRead, "Worker.java:10", "counter"),
            make_ev(2, "T1", EventKind::MemWrite, "Worker.java:20", "counter"),
        ];

        seed_run(
            &store,
            "fail_a",
            1,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "exception".to_string(),
                message: "AssertionError: bad count\nat Worker.run(Worker.java:10)".to_string(),
                step: Some(2),
                thread: Some("T0".to_string()),
                location: Some(LocationInfo {
                    file: "Worker.java".to_string(),
                    line: Some(10),
                    function: Some("run".to_string()),
                }),
                deadlock: None,
                divergence: None,
            }),
            fail_evs.clone(),
        );
        seed_run(
            &store,
            "fail_b",
            2,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "exception".to_string(),
                message: "AssertionError: bad count\nat Worker.run(Worker.java:10)".to_string(),
                step: Some(2),
                thread: Some("T0".to_string()),
                location: Some(LocationInfo {
                    file: "Worker.java".to_string(),
                    line: Some(10),
                    function: Some("run".to_string()),
                }),
                deadlock: None,
                divergence: None,
            }),
            fail_evs,
        );
        seed_run(&store, "pass_a", 3, RunStatus::Pass, None, pass_evs);
        seed_run(
            &store,
            "other_fail",
            4,
            RunStatus::Fail,
            Some(FailureInfo {
                kind: "exception".to_string(),
                message: "NullPointerException: boom".to_string(),
                step: Some(1),
                thread: Some("T1".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            vec![make_ev(0, "T0", EventKind::RunStart, "", "")],
        );

        let args = ClusterArgs {
            store: Some(store_path.clone()),
            target: None,
            limit: 200,
            run_id: vec![
                "fail_a".to_string(),
                "fail_b".to_string(),
                "pass_a".to_string(),
            ],
            json: false,
        };
        let mut buf = Vec::new();
        let rc = handle_cluster_to_writer(&args, &mut buf).unwrap();
        assert_eq!(rc, 0);
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("cluster: 1 distinct bugs across 2 failing seeds"));
        assert!(out.contains("cluster-1: count=2"));
        assert!(out.contains("Worker.java:10 before Worker.java:20 (score=-1.000"));
        assert!(out.contains("next: rewind where fail_a"));
        assert!(out.contains("next: rewind confirm fail_a"));
        assert!(out.contains("next: rewind minimize fail_a"));

        let json_args = ClusterArgs {
            store: Some(store_path),
            target: Some("FlakyTest".to_string()),
            limit: 200,
            run_id: Vec::new(),
            json: true,
        };
        let mut jbuf = Vec::new();
        assert_eq!(handle_cluster_to_writer(&json_args, &mut jbuf).unwrap(), 0);
        let jval: Value = serde_json::from_slice(&jbuf).unwrap();
        assert_eq!(jval["distinctBugs"], 2);
        assert_eq!(jval["failingRuns"], 3);
        assert!(!jval["next"].as_array().unwrap().is_empty());
    }

    #[test]
    fn handle_replay_fork_dry_run_reconstructs_order_and_pointers() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("TEST-com.example.PolluterTest.xml"),
            r#"<testsuite name="com.example.PolluterTest" tests="1" failures="0" errors="0" time="0.1" timestamp="2026-12-09T10:00:01Z" hostname="ci-node-2"/>"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("TEST-com.example.VictimTest.xml"),
            r#"<testsuite name="com.example.VictimTest" tests="1" failures="1" errors="0" time="0.1" timestamp="2026-12-09T10:00:03Z" hostname="ci-node-2"/>"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("TEST-com.example.CleanTest.xml"),
            r#"<testsuite name="com.example.CleanTest" tests="1" failures="0" errors="0" time="0.1" timestamp="2026-12-09T10:00:02Z" hostname="ci-node-1"/>"#,
        )
        .unwrap();

        let args = ReplayForkArgs {
            junit_xml_dir: dir.path().to_path_buf(),
            hostname: None,
            dry_run: true,
            seed: 0,
            strategy: CliStrategy::Pct,
            store: None,
            json: false,
            jvm: JvmCliExtra::default(),
        };
        let mut buf = Vec::new();
        let rc = handle_replay_fork_to_writer(&args, &mut buf).unwrap();
        assert_eq!(rc, 0);
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("hostname=ci-node-2 classes=2 failing_classes=1 dry_run=true"));
        assert!(out.contains("1. com.example.PolluterTest"));
        assert!(out.contains("2. com.example.VictimTest [FAILED IN XML]"));
        assert!(out.contains(
            "next: rewind bisect-order --runtime jvm --junit -- com.example.PolluterTest com.example.VictimTest"
        ));
        assert!(out.contains("next: rewind check --runtime jvm --junit -- com.example.VictimTest"));

        let json_args = ReplayForkArgs {
            json: true,
            ..args
        };
        let mut jbuf = Vec::new();
        assert_eq!(handle_replay_fork_to_writer(&json_args, &mut jbuf).unwrap(), 0);
        let jval: Value = serde_json::from_slice(&jbuf).unwrap();
        assert_eq!(jval["dryRun"], true);
        assert_eq!(jval["plan"]["selectedHostname"], "ci-node-2");
        assert_eq!(
            jval["plan"]["orderedClasses"],
            json!(["com.example.PolluterTest", "com.example.VictimTest"])
        );
    }

    #[test]
    fn handle_audit_blindspots_offline_from_manifest_and_syscall_log() {
        let dir = tempdir().unwrap();
        let manifest_path = dir.path().join("manifest.json");
        let trace_path = dir.path().join("strace.log");

        let mut manifest = InputManifest::new();
        manifest
            .files_read
            .insert("config/app.yaml".to_string(), None);
        manifest.write_to_file(&manifest_path).unwrap();

        fs::write(
            &trace_path,
            format!(
                "openat(AT_FDCWD, \"{}/config/app.yaml\", O_RDONLY) = 3\n\
                 openat(AT_FDCWD, \"{}/native/secret.bin\", O_RDONLY) = 4\n\
                 openat(AT_FDCWD, \"/usr/lib/libSystem.B.dylib\", O_RDONLY) = 5\n",
                dir.path().display(),
                dir.path().display()
            ),
        )
        .unwrap();

        let args = AuditBlindspotsArgs {
            manifest: Some(manifest_path.clone()),
            syscall_log: Some(trace_path.clone()),
            project_root: Some(dir.path().to_path_buf()),
            include_runtime_libs: false,
            runtime: RuntimeChoice::Auto,
            store: None,
            json: false,
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            target: Vec::new(),
        };
        let mut buf = Vec::new();
        let rc = handle_audit_blindspots_to_writer(&args, &mut buf).unwrap();
        assert_eq!(rc, 1);
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("coverage=50.0%"));
        assert!(out.contains("unobserved native/JNI file opens (1):"));
        assert!(out.contains("[workspace_file] native/secret.bin"));
        assert!(!out.contains("libSystem.B.dylib"));
        assert!(out.contains("next: rewind ls"));

        let json_args = AuditBlindspotsArgs {
            json: true,
            ..args
        };
        let mut jbuf = Vec::new();
        assert_eq!(
            handle_audit_blindspots_to_writer(&json_args, &mut jbuf).unwrap(),
            1
        );
        let jval: Value = serde_json::from_slice(&jbuf).unwrap();
        assert_eq!(jval["coveragePct"], 50.0);
        assert_eq!(jval["unobservedNativeOpens"].as_array().unwrap().len(), 1);
        assert!(!jval["next"].as_array().unwrap().is_empty());
    }

    #[test]
    fn cluster_output_and_next_pointers_exclude_harness_errors_from_where_prove() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let h_rec = seed_run(&store, "harn1111", 0, RunStatus::HarnessError, None, vec![]);
        let report = ClusterReport {
            summary: "0 distinct bugs across 0 failing seeds".to_string(),
            total_runs: 1,
            passing_runs: 0,
            failing_runs: 0,
            harness_errors: 1,
            outcome_breakdown: Default::default(),
            distinct_bugs: 0,
            clusters: Vec::new(),
            ordering_predicates: Vec::new(),
            perturbation_induced_failures: 0,
            original_race_failures: 0,
            signature_matched_runs: 0,
            unmatched_failures: 0,
        };
        let next = build_cluster_next_pointers(&report, &[h_rec], None);
        assert_eq!(
            next,
            vec![
                "rewind triage --run-id harn1111",
                "rewind ls --status harness_error",
            ]
        );
        assert!(!next.iter().any(|c| c.contains("rewind where") || c.contains("rewind prove")));

        let mut buf = Vec::new();
        write_cluster_output(&report, dir.path(), &next, false, &mut buf).unwrap();
        let txt = String::from_utf8(buf).unwrap();
        assert!(txt.contains("harness_errors=1"));
    }

    #[test]
    fn queue_delay_sweep_output_and_next_pointers_format_text_and_json() {
        use clap::Parser;
        use rewind_core::schema::PerturbationConfig;

        #[derive(Parser)]
        struct WrapBisect {
            #[command(flatten)]
            args: BisectTimeArgs,
        }

        let b = WrapBisect::try_parse_from([
            "bisect-time",
            "--queue-delay",
            "--queue-delay-min-ms",
            "10",
            "--queue-delay-max-ms",
            "500",
            "--tolerance-ms",
            "5",
            "--",
            "com.example.AsyncTest#race",
        ])
        .unwrap();
        assert!(b.args.queue_delay);
        assert_eq!(b.args.queue_delay_min_ms, Some(10));
        assert_eq!(b.args.queue_delay_max_ms, Some(500));
        assert_eq!(b.args.tolerance_ms, Some(5));

        #[derive(Parser)]
        struct WrapSweep {
            #[command(flatten)]
            args: QueueDelaySweepArgs,
        }
        let s = WrapSweep::try_parse_from([
            "sweep-queue-delay",
            "--queue-delay-min-ms",
            "0",
            "--queue-delay-max-ms",
            "2000",
            "--",
            "tests/test_async.py::test_timeout",
        ])
        .unwrap();
        assert_eq!(s.args.queue_delay_min_ms, 0);
        assert_eq!(s.args.queue_delay_max_ms, 2000);
        assert_eq!(s.args.tolerance_ms, 1);

        let report = QueueDelayBisectReport {
            min_delay_ms: 0,
            max_delay_ms: 1000,
            min_status: RunStatus::Pass,
            max_status: RunStatus::Fail,
            transition_found: true,
            last_pass_delay_ms: Some(49),
            first_fail_delay_ms: Some(50),
            smallest_flip_delay_ms: Some(50),
            first_fail_run_id: Some("qd000001".to_string()),
            flip_run_id: Some("qd000001".to_string()),
            probes_executed: 11,
        };
        let req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "com.example.AsyncTest#race".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100_000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:00".to_string(),
            runtime_version: "21".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "junit".to_string(),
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
            wall_timeout_ms: 60_000,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        let next = build_queue_delay_next_pointers(&report, &req, None);
        assert_eq!(next[0], "rewind where qd000001");
        assert_eq!(
            next[1],
            "rewind check --queue-delay-max-ms 50 --runtime jvm --junit -- com.example.AsyncTest#race"
        );
        assert_eq!(next[2], "rewind replay qd000001");

        let mut txt_buf = Vec::new();
        write_queue_delay_output(&report, Path::new("/tmp/store"), &next, false, &mut txt_buf)
            .unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(txt.contains("sweep-queue-delay: range=[0ms .. 1000ms]"));
        assert!(txt.contains("first_fail: 50ms first_fail_run_id=qd000001"));
        assert!(txt.contains("next: rewind where qd000001"));
        assert!(txt.contains("next: rewind check --queue-delay-max-ms 50"));

        let mut json_buf = Vec::new();
        write_queue_delay_output(&report, Path::new("/tmp/store"), &next, true, &mut json_buf)
            .unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["firstFailDelayMs"], 50);
        assert_eq!(val["firstFailRunId"], "qd000001");
        assert_eq!(val["next"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn sleep_sweep_output_separates_perturbation_and_original_race_flips() {
        use clap::Parser;
        use rewind_core::sleep_sweep::{
            SleepScaleMode, SleepSite, SleepSweepProbeResult, SleepSweepReport,
        };

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: SleepSweepArgs,
        }

        let parsed = Wrap::try_parse_from([
            "sleep-sweep",
            "--expected-signature",
            "assert:race failed",
            "--signature-file",
            "sig.txt",
            "--",
            "tests/test_sleep.py::test_race",
        ])
        .unwrap();
        assert_eq!(parsed.args.expected_signature, vec!["assert:race failed"]);
        assert_eq!(parsed.args.signature_file, Some(PathBuf::from("sig.txt")));

        let site_orig = SleepSite {
            step: 4,
            loc: "App.java:20".to_string(),
            op: "sleep".to_string(),
            tid: "T1".to_string(),
            delta_ns: Some(1_000_000),
            detail: String::new(),
        };
        let site_never = SleepSite {
            step: 7,
            loc: "App.java:45".to_string(),
            op: "sleep".to_string(),
            tid: "T2".to_string(),
            delta_ns: Some(2_000_000),
            detail: String::new(),
        };

        let report = SleepSweepReport {
            baseline_run_id: "base0001".to_string(),
            baseline_status: RunStatus::Pass,
            discovered_sites: vec![site_orig.clone(), site_never.clone()],
            probes: vec![
                SleepSweepProbeResult {
                    site: site_orig.clone(),
                    mode: SleepScaleMode::ZeroX,
                    fork_from_step: 3,
                    run_id: "probe_orig".to_string(),
                    status: RunStatus::Fail,
                    flipped: true,
                    failure_message: Some("race failed".to_string()),
                    perturbation_induced: Some(false),
                    perturbation_kind: None,
                    signature_matched: Some(true),
                    seed: None,
                    timing_margin_ns: None,
                },
                SleepSweepProbeResult {
                    site: site_never.clone(),
                    mode: SleepScaleMode::Never,
                    fork_from_step: 6,
                    run_id: "probe_pert".to_string(),
                    status: RunStatus::Timeout,
                    flipped: true,
                    failure_message: Some("timeout under never".to_string()),
                    perturbation_induced: Some(true),
                    perturbation_kind: Some("sleep_never".to_string()),
                    signature_matched: Some(false),
                    seed: None,
                    timing_margin_ns: None,
                },
                SleepSweepProbeResult {
                    site: site_orig.clone(),
                    mode: SleepScaleMode::Starve,
                    fork_from_step: 0,
                    run_id: "probe_starve".to_string(),
                    status: RunStatus::Fail,
                    flipped: true,
                    failure_message: Some("expected 42".to_string()),
                    perturbation_induced: None,
                    perturbation_kind: None,
                    signature_matched: None,
                    seed: Some(2),
                    timing_margin_ns: Some(1_000_000),
                },
            ],
            flipping_sites: vec![site_orig, site_never],
            retained_run_ids: vec![
                "base0001".to_string(),
                "probe_orig".to_string(),
                "probe_pert".to_string(),
            ],
            perturbation_induced_flips: 1,
            original_race_flips: 1,
            signature_matched_runs: 1,
            unmatched_failures: 1,
        };

        let next = build_sleep_sweep_next_pointers(&report, None);
        let mut txt_buf = Vec::new();
        write_sleep_sweep_output(&report, Path::new("/tmp/store"), &next, false, &mut txt_buf)
            .unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(
            txt.contains("original_race_flips=1 perturbation_induced_flips=1"),
            "txt={txt}"
        );
        assert!(
            txt.contains("signature: matched=1 unmatched_failures=1"),
            "txt={txt}"
        );
        assert!(
            txt.contains("probe [0x] @ App.java:20 (fork_step=3): run=probe_orig status=fail flipped=true [signature:matched]"),
            "txt={txt}"
        );
        assert!(
            txt.contains("probe [never] @ App.java:45 (fork_step=6): run=probe_pert status=timeout flipped=true [perturbation:sleep_never] [signature:unmatched]"),
            "txt={txt}"
        );
        assert!(
            txt.contains("probe [starve] @ App.java:20 (full run, seed=2): run=probe_starve status=fail flipped=true [timing_margin margin_ns=1000000]"),
            "txt={txt}"
        );
    }

    #[test]
    fn f06_bisect_time_exit_code_and_text_output_reflect_verdict_and_inconclusive_reason() {
        assert_eq!(bisect_time_exit_code(BisectVerdict::AllPassed), 0);
        assert_eq!(bisect_time_exit_code(BisectVerdict::TransitionFound), 1);
        assert_eq!(bisect_time_exit_code(BisectVerdict::AllFailed), 1);
        assert_eq!(bisect_time_exit_code(BisectVerdict::Inconclusive), 2);

        // Even when from_status=fail and to_status=pass (so to_status.is_pass() is true and
        // transition_found is false), Inconclusive never exits 0 and prints inconclusive_reason.
        let report = BisectTimeReport {
            from_epoch_ms: 0,
            to_epoch_ms: 1000,
            from_status: RunStatus::Fail,
            to_status: RunStatus::Pass,
            transition_found: false,
            last_pass_epoch_ms: Some(1000),
            last_pass_utc: Some(format_epoch_utc(1000)),
            first_fail_epoch_ms: Some(0),
            first_fail_utc: Some(format_epoch_utc(0)),
            first_fail_run_id: Some("bt000001".to_string()),
            probes_executed: 3,
            preset_results: Vec::new(),
            verdict: BisectVerdict::Inconclusive,
            inconclusive_reason: Some(
                "probe at 1970-01-01T00:00:00.500Z (500ms) failed with a different failure signature"
                    .to_string(),
            ),
            outcome_breakdown: Default::default(),
        };
        assert_ne!(bisect_time_exit_code(report.verdict), 0);
        let next = build_bisect_time_next_pointers(&report, None);
        let mut buf = Vec::new();
        write_bisect_time_output(&report, Path::new("/tmp/store"), &next, false, &mut buf)
            .unwrap();
        let txt = String::from_utf8(buf).unwrap();
        assert!(txt.contains("verdict=inconclusive"), "txt={txt}");
        assert!(
            txt.contains("inconclusive_reason: probe at 1970-01-01T00:00:00.500Z (500ms) failed with a different failure signature"),
            "txt={txt}"
        );
    }
}
