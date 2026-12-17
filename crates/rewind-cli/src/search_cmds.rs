//! Search, sweep, confirmation, and static/trace CLI handlers.

use crate::commands::{infer_check_runtime, RuntimeChoice};
use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg, store_flag};
use anyhow::{bail, Result};
use clap::Args;
use rewind_cli_common::cli::{
    effective_timezone_for_clock_epoch, parse_duration_ns, resolve_wall_timeout_ms,
    validate_cli_strategy, CheckArgs, CliGranularity, CliStrategy, PerturbationArgs,
};
use rewind_cli_common::commands::{
    flush_ignoring_broken_pipe, load_recorded_launch_policy, validate_python_target_bci_set,
    write_line_ignoring_broken_pipe, CliBackend, RecordedLaunchPolicy, ResolvedRunContext,
};
use rewind_core::bisect_time::{
    execute_bisect_time, execute_queue_delay_bisect, format_epoch_utc, parse_epoch_millis,
    BisectTimeConfig, BisectTimeReport, BisectVerdict, QueueDelayBisectConfig,
    QueueDelayBisectReport,
};
use rewind_core::confirm::{execute_confirm_with_policy, ConfirmReport, ConfirmStatus};
use rewind_core::runner::{RunRequest, WorkerAdapter};
use rewind_core::scan::{scan_directory, ScanFinding, ScanReport, SmellKind};
use rewind_core::schema::{
    RuntimeKind, RunRecord, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::sleep_sweep::{execute_sleep_sweep_with_signature, SleepSweepReport};
use rewind_core::store::{resolve_store_dir, resolve_store_for_run, RunStore};
use rewind_core::sweep_env::{execute_sweep_env, SweepEnvReport};
use rewindjvm_cli::{JvmBackend, JvmCliExtra};
use rewindpy_cli::{PythonBackend, PythonCliExtra};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Execution parameters for `rewind check --confirm <RUN_ID>`.
pub(crate) struct ConfirmParams<'a> {
    pub run_id: &'a str,
    pub attempts: usize,
    pub runtime: RuntimeChoice,
    pub store: Option<&'a Path>,
    pub json: bool,
    pub port_isolation: bool,
    pub port_range_base: Option<u16>,
    pub port_range_size: Option<u16>,
    pub netns: bool,
    pub no_warm_pool: bool,
    pub jvm: &'a JvmCliExtra,
    pub python: &'a PythonCliExtra,
}

/// Execution parameters for `rewind check --sleep-sweep`.
pub(crate) struct SleepSweepParams<'a> {
    pub runtime: RuntimeChoice,
    pub check: &'a CheckArgs,
    pub expected_signature: &'a [String],
    pub signature_file: Option<&'a Path>,
    pub jvm: &'a JvmCliExtra,
    pub python: &'a PythonCliExtra,
}

/// CLI arguments for `rewind bisect time`.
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

/// Execution parameters for `rewind check --sweep-queue-delay` (and `bisect time --queue-delay`).
pub(crate) struct QueueDelaySweepParams<'a> {
    pub queue_delay_min_ms: u64,
    pub queue_delay_max_ms: u64,
    pub tolerance_ms: u64,
    pub runtime: RuntimeChoice,
    pub check: &'a CheckArgs,
    pub jvm: &'a JvmCliExtra,
    pub python: &'a PythonCliExtra,
}

/// Execution parameters for `rewind check --sweep-env`.
pub(crate) struct SweepEnvParams<'a> {
    pub manifest: Option<&'a Path>,
    pub all_factors: bool,
    pub runtime: RuntimeChoice,
    pub check: &'a CheckArgs,
    pub jvm: &'a JvmCliExtra,
    pub python: &'a PythonCliExtra,
}

/// CLI arguments for `rewind hunt scan`.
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

pub(crate) fn build_run_request_from_check_and_ctx(
    check: &CheckArgs,
    ctx: ResolvedRunContext,
    conflict_sites: Vec<String>,
    wall_timeout_ms: u64,
    timeout_virtual_ns: u64,
    no_cache: bool,
) -> (Box<dyn WorkerAdapter>, RunRequest) {
    let virtual_cpus = if ctx.virtual_cpus == 0 {
        DEFAULT_VIRTUAL_CPUS
    } else {
        ctx.virtual_cpus
    };
    let timezone = effective_timezone_for_clock_epoch(&ctx.timezone, ctx.perturbations.clock_epoch);
    let locale = if ctx.locale.is_empty() {
        DEFAULT_LOCALE.to_string()
    } else {
        ctx.locale
    };
    let fault_inject: Vec<String> = check
        .fault_inject
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let req = RunRequest {
        runtime: ctx.runtime,
        target: ctx.target,
        mode: rewind_core::runner::RunMode::Check,
        strategy: check.strategy.into(),
        seed: check.seed,
        depth: check.depth,
        max_steps: check.max_steps,
        timeout_virtual_ns,
        debug: check.debug,
        inputs_hash: ctx.inputs_hash,
        runtime_version: ctx.runtime_version,
        unmanaged_block_ms: unmanaged_block_ms_from_env(),
        target_kind: ctx.target_kind,
        preempt_on: ctx.preempt_on,
        detect_external_io: check.detect_external_io,
        fail_on_external_io: check.fail_on_external_io,
        fault_inject,
        granularity: check.granularity.as_str().to_string(),
        virtual_cpus,
        timezone,
        locale,
        perturbations: ctx.perturbations,
        pct_horizon: None,
        conflict_sites,
        first_concurrent_step: None,
        last_concurrent_step: None,
        pass_fast: false,
        no_cache,
        wall_timeout_ms,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: check.port_isolation,
        port_range_base: check.port_range_base,
        port_range_size: check.port_range_size,
        netns: check.netns,
        snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
        no_warm_pool: check.no_warm_pool,
    };

    (ctx.adapter, req)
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
        mode: rewind_core::runner::RunMode::Check,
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

fn resolve_target_execution_from_check_args(
    runtime_choice: RuntimeChoice,
    check: &CheckArgs,
    jvm: &JvmCliExtra,
    python: &PythonCliExtra,
) -> Result<TargetExecutionSetup> {
    validate_cli_strategy(check.strategy, check.perturbations.target_bci_set.as_deref())?;
    let timeout_virtual_ns = parse_duration_ns(&check.timeout_virtual)?;
    let wall_timeout_ms = resolve_wall_timeout_ms(check.wall_timeout.as_deref())?;
    let effective_args = check.with_resolved_perturbations();
    if effective_args.netns {
        rewind_core::runner::validate_netns_support()?;
    }
    if effective_args.port_isolation
        || effective_args.port_range_base.is_some()
        || effective_args.port_range_size.is_some()
    {
        rewind_core::runner::compute_port_range_for_attempt(
            effective_args.port_range_base,
            effective_args.port_range_size,
            0,
        )?;
    }
    let resolved_perturbations = effective_args.try_resolved_perturbations()?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let runtime = infer_check_runtime(runtime_choice, &effective_args.target, jvm, python, &cwd);

    let mut ctx = match runtime {
        RuntimeKind::Jvm => {
            let backend = JvmBackend { extra: jvm.clone() };
            backend.resolve_for_check(&effective_args, timeout_virtual_ns)?
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: python.clone(),
            };
            backend.resolve_for_check(&effective_args, timeout_virtual_ns)?
        }
    };
    let conflict_sites = if let Some(ref spec) = effective_args.perturbations.target_bci_set {
        match ctx.runtime {
            RuntimeKind::Jvm => {
                let bci_set =
                    rewind_core::classfile::slicer::TargetBciSet::from_path_or_json(spec)?;
                bci_set.to_conflict_sites()
            }
            RuntimeKind::Python => validate_python_target_bci_set(spec)?,
        }
    } else {
        Vec::new()
    };
    ctx.perturbations = resolved_perturbations;
    rewind_core::prng::perturbation_caps::enforce_request_capabilities(
        &mut ctx.perturbations,
        effective_args.port_isolation,
        ctx.runtime,
        effective_args.all_deterministic,
    )?;

    let store_dir = resolve_store_dir(effective_args.store.as_deref());
    let store = RunStore::new(store_dir.clone());
    let (adapter, req) = build_run_request_from_check_and_ctx(
        &effective_args,
        ctx,
        conflict_sites,
        wall_timeout_ms,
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
    let check_args = build_check_args(
        target,
        store_arg.map(Path::to_path_buf),
        seed,
        strategy,
        max_steps,
        timeout_virtual.to_string(),
    );
    resolve_target_execution_from_check_args(runtime_choice, &check_args, jvm, python)
}

fn write_json_with_next(out: &mut impl Write, val: Value, next: Vec<String>) -> Result<()> {
    let wrapped = attach_next_json(val, next);
    write_line_ignoring_broken_pipe(out, format_args!("{}", serde_json::to_string_pretty(&wrapped)?))?;
    flush_ignoring_broken_pipe(out)
}

// ============================================================================
// 1. rewind check --confirm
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
        format!("rewind inspect where {focus_id}{sflag}"),
        format!("rewind replay minimize {focus_id}{sflag}"),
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
            "confirm {}: {} candidate(s) ({} confirmed, {} benign, {} inconclusive, {} total attempts)",
            report.parent_run_id,
            report.total_candidates,
            report.confirmed_count,
            report.benign_count,
            report.inconclusive_count,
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
            ConfirmStatus::Inconclusive => "inconclusive",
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
            None if entry.status == ConfirmStatus::Inconclusive => {
                let kind = entry.failure_kind.as_deref().unwrap_or("");
                let msg = entry
                    .failure_message
                    .as_deref()
                    .and_then(|m| m.lines().next())
                    .unwrap_or("");
                match (kind.is_empty(), msg.is_empty()) {
                    (false, false) => format!(" reason={kind} ({msg})"),
                    (false, true) => format!(" reason={kind}"),
                    (true, false) => format!(" ({msg})"),
                    (true, true) => String::new(),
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

pub(crate) fn confirm_exit_code(report: &ConfirmReport) -> i32 {
    if report.confirmed_count > 0 {
        1
    } else if report.inconclusive_count > 0 {
        2
    } else {
        0
    }
}

fn build_confirm_launch_policy(
    parent: &RunRecord,
    parent_dir: &Path,
    runtime: RuntimeKind,
    resolved_target_kind: &str,
    resolved_preempt_on: &str,
    args: &ConfirmParams<'_>,
) -> RecordedLaunchPolicy {
    let mut policy = load_recorded_launch_policy(parent, Some(parent_dir));
    let target_kind_override = match runtime {
        RuntimeKind::Jvm => args.jvm.junit,
        RuntimeKind::Python => {
            !matches!(args.python.runner, rewindpy_cli::project::RunnerMode::Auto)
        }
    };
    if (target_kind_override || policy.target_kind.is_none())
        && !resolved_target_kind.trim().is_empty()
    {
        policy.target_kind = Some(resolved_target_kind.to_string());
    }
    if (args.python.preempt_on.is_some() || policy.preempt_on.is_none())
        && !resolved_preempt_on.trim().is_empty()
    {
        policy.preempt_on = Some(resolved_preempt_on.to_string());
    }
    if args.port_isolation {
        policy.port_isolation = true;
    }
    if args.port_range_base.is_some() {
        policy.port_range_base = args.port_range_base;
    }
    if args.port_range_size.is_some() {
        policy.port_range_size = args.port_range_size;
    }
    if args.netns {
        policy.netns = true;
        policy.no_warm_pool = true;
    }
    if args.no_warm_pool {
        policy.no_warm_pool = true;
    }
    policy
}

/// Handler for `rewind check --confirm <RUN_ID>`.
pub(crate) fn handle_confirm(args: &ConfirmParams<'_>) -> Result<i32> {
    if args.attempts == 0 {
        bail!("confirm requires --attempts >= 1");
    }
    let (store, parent, parent_dir, store_dir) =
        resolve_store_for_run(args.run_id, args.store, None)?;
    let runtime = match args.runtime {
        RuntimeChoice::Auto => parent.runtime,
        RuntimeChoice::Jvm => RuntimeKind::Jvm,
        RuntimeChoice::Python => RuntimeKind::Python,
    };

    let (adapter, target_kind, preempt_on) = match runtime {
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

    let policy =
        build_confirm_launch_policy(&parent, &parent_dir, runtime, &target_kind, &preempt_on, args);
    let report = execute_confirm_with_policy(
        &store,
        adapter.as_ref(),
        &parent,
        &parent_dir,
        args.attempts,
        Some(policy),
    )?;
    let next = build_confirm_next_pointers(&report, args.store);

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_confirm_output(&report, &store_dir, &next, args.json, &mut out)?;
    Ok(confirm_exit_code(&report))
}

// ============================================================================
// 2. rewind check --sleep-sweep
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
                "rewind inspect where {} --step {}{sflag}",
                probe.run_id, probe.site.step
            ));
            if next.len() >= 3 {
                break;
            }
        }
    }
    if next.is_empty() {
        next.push(format!("rewind inspect where {}{sflag}", report.baseline_run_id));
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
            "sleep-sweep: baseline={} status={} discovered_sites={} probes={} flipping_sites={} invalid_probes={} inconclusive={}",
            report.baseline_run_id,
            report.baseline_status,
            report.discovered_sites.len(),
            report.probes.len(),
            report.flipping_sites.len(),
            report.invalid_probes,
            report.inconclusive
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
            if let Some(oc) = probe.outcome_class.filter(|c| !c.is_valid_run()) {
                annotations.push(format!("[invalid_outcome:{oc}]"));
            }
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

pub(crate) fn sleep_sweep_exit_code(report: &SleepSweepReport) -> i32 {
    let baseline_valid = report.baseline_outcome.map_or(
        report.baseline_status.is_pass() || report.baseline_status.is_test_failure(),
        |c| c.is_valid_run(),
    );
    let baseline_failed = report.baseline_outcome.map_or(
        report.baseline_status.is_test_failure(),
        |c| c == rewind_core::schema::OutcomeClass::TargetFailure,
    );
    if !baseline_valid {
        2
    } else if !report.flipping_sites.is_empty() || baseline_failed {
        1
    } else if report.inconclusive
        || report.invalid_probes > 0
        || report.outcome_breakdown.invalid_runs() > 0
    {
        2
    } else {
        0
    }
}

/// Handler for `rewind check --sleep-sweep`.
pub(crate) fn handle_sleep_sweep(args: &SleepSweepParams<'_>) -> Result<i32> {
    let setup = resolve_target_execution_from_check_args(
        args.runtime,
        args.check,
        args.jvm,
        args.python,
    )?;

    let expected_sig = crate::commands::load_expected_signature(
        args.expected_signature,
        args.signature_file,
    )?;
    let report = execute_sleep_sweep_with_signature(
        &setup.store,
        setup.adapter.as_ref(),
        &setup.req,
        expected_sig.as_ref(),
    )?;
    let next = build_sleep_sweep_next_pointers(&report, args.check.store.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_sleep_sweep_output(&report, &setup.store_dir, &next, args.check.json, &mut out)?;
    Ok(sleep_sweep_exit_code(&report))
}

// ============================================================================
// 3. rewind bisect time
// ============================================================================

fn build_bisect_time_next_pointers(
    report: &BisectTimeReport,
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    if let Some(ref run_id) = report.first_fail_run_id {
        vec![
            format!("rewind inspect where {run_id}{sflag}"),
            format!("rewind replay {run_id}{sflag}"),
            format!("rewind prove {run_id}{sflag}"),
        ]
    } else if let Some(preset) = report.preset_results.iter().find(|p| !p.passed) {
        vec![
            format!("rewind inspect where {}{sflag}", preset.run_id),
            format!("rewind replay {}{sflag}", preset.run_id),
            format!("rewind prove {}{sflag}", preset.run_id),
        ]
    } else {
        vec![format!("rewind inspect ls{sflag}")]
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

fn bisect_time_report_exit_code(report: &BisectTimeReport) -> i32 {
    if report.verdict == BisectVerdict::AllPassed && report.preset_results.iter().any(|p| !p.passed)
    {
        return if report
            .preset_results
            .iter()
            .any(|p| !p.passed && p.status.is_test_failure())
        {
            1
        } else {
            2
        };
    }
    bisect_time_exit_code(report.verdict)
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
            let run_disp = if preset.pruned || preset.run_id.is_empty() {
                "<pruned>"
            } else {
                preset.run_id.as_str()
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  preset {}: {} ({}ms) status={} run_id={}",
                    preset.preset,
                    preset.epoch_utc,
                    preset.epoch_ms,
                    preset.status,
                    run_disp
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
        next.push(format!("rewind inspect where {run_id}{sflag}"));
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
        next.push(format!("rewind inspect ls{sflag}"));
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
            "sweep-queue-delay: range=[{}ms .. {}ms] verdict={} min_status={} max_status={} transition_found={} probes={}",
            report.min_delay_ms,
            report.max_delay_ms,
            bisect_time_verdict_label(report.verdict),
            report.min_status,
            report.max_status,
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

/// Handler for `rewind check --sweep-queue-delay` (and `bisect time --queue-delay`).
pub(crate) fn handle_queue_delay_sweep(args: &QueueDelaySweepParams<'_>) -> Result<i32> {
    let setup = resolve_target_execution_from_check_args(
        args.runtime,
        args.check,
        args.jvm,
        args.python,
    )?;
    if setup.req.runtime != RuntimeKind::Jvm {
        bail!(
            "queue-delay bisection (--queue-delay / --sweep-queue-delay) is only supported for the JVM runtime (got {}); Python queue-delay injection is not supported",
            setup.req.runtime
        );
    }

    let cfg = QueueDelayBisectConfig {
        min_delay_ms: args.queue_delay_min_ms,
        max_delay_ms: args.queue_delay_max_ms,
        tolerance_ms: args.tolerance_ms.max(1),
    };
    let report = execute_queue_delay_bisect(&setup.store, setup.adapter.as_ref(), &setup.req, &cfg)?;
    let next = build_queue_delay_next_pointers(&report, &setup.req, args.check.store.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_queue_delay_output(&report, &setup.store_dir, &next, args.check.json, &mut out)?;
    Ok(bisect_time_exit_code(report.verdict))
}

/// CLI handler for `rewind bisect time`.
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
        let mut check_args = build_check_args(
            args.target.clone(),
            args.store.clone(),
            args.seed,
            CliStrategy::Pct,
            100_000,
            "30s".to_string(),
        );
        check_args.json = args.json;
        let sweep_params = QueueDelaySweepParams {
            queue_delay_min_ms: args.queue_delay_min_ms.unwrap_or(0),
            queue_delay_max_ms: args.queue_delay_max_ms.unwrap_or(5_000),
            tolerance_ms: tol,
            runtime: args.runtime,
            check: &check_args,
            jvm: &args.jvm,
            python: &args.python,
        };
        return handle_queue_delay_sweep(&sweep_params);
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
    Ok(bisect_time_report_exit_code(&report))
}

// ============================================================================
// 4. rewind check --sweep-env
// ============================================================================

fn build_sweep_env_next_pointers(report: &SweepEnvReport, store: Option<&Path>) -> Vec<String> {
    let sflag = store_flag(store);
    let mut next = Vec::new();
    for flip in &report.flipping_factors {
        next.push(format!("rewind inspect where {}{sflag}", flip.run_id));
        if next.len() >= 2 {
            break;
        }
    }
    if let Some(first_flip) = report.flipping_factors.first() {
        next.push(format!("rewind replay {}{sflag}", first_flip.run_id));
    } else {
        next.push(format!("rewind inspect where {}{sflag}", report.baseline_run_id));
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
            "sweep-env: baseline={} status={} manifest_found={} tested={} flipping={} inconclusive={}",
            report.baseline_run_id,
            report.baseline_status,
            report.manifest_used,
            report.factors_tested.len(),
            report.flipping_factors.len(),
            report.inconclusive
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
            let run_disp = if entry.pruned || entry.run_id.is_empty() {
                "<pruned>"
            } else {
                entry.run_id.as_str()
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  {}={val_disp} (manifest_observed={}): run={} status={} flipped={}",
                    entry.factor,
                    entry.observed_in_manifest,
                    run_disp,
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

pub(crate) fn sweep_env_exit_code(report: &SweepEnvReport) -> i32 {
    if report.baseline_outcome.is_some_and(|c| !c.is_valid_run()) {
        2
    } else if !report.flipping_factors.is_empty() {
        1
    } else if report.inconclusive || report.outcome_breakdown.invalid_runs() > 0 {
        2
    } else {
        0
    }
}

/// Handler for `rewind check --sweep-env`.
pub(crate) fn handle_sweep_env(args: &SweepEnvParams<'_>) -> Result<i32> {
    let setup = resolve_target_execution_from_check_args(
        args.runtime,
        args.check,
        args.jvm,
        args.python,
    )?;

    let report = execute_sweep_env(
        &setup.store,
        setup.adapter.as_ref(),
        &setup.req,
        args.manifest,
        args.all_factors,
    )?;
    let next = build_sweep_env_next_pointers(&report, args.check.store.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_sweep_env_output(&report, &setup.store_dir, &next, args.check.json, &mut out)?;
    Ok(sweep_env_exit_code(&report))
}

// ============================================================================
// 5. rewind hunt scan
// ============================================================================

/// Perturbation flag that makes `rewind check` exercise a smell (`None` for `sleep`, which
/// has `rewind check --sleep-sweep`).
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
            next.push(format!("rewind check --sleep-sweep {runtime} -- {target}"));
        }
    }
    if next.is_empty() {
        if report.findings.iter().any(|f| f.is_low()) {
            next.push(format!(
                "rewind hunt scan --dir {} --include-low",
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

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::schema::RunStatus;
    use std::fs;
    use tempfile::tempdir;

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
        // perturbations, sleep -> check --sleep-sweep; JVM targets run through JUnit.
        assert!(
            text_out.contains(
                "next: rewind check --runtime jvm --junit --seeds 50 --test-order-seed 1 --all-deterministic -- com.acme.TimerTest"
            ),
            "{text_out}"
        );
        assert!(text_out.contains("next: rewind check --sleep-sweep --runtime jvm --junit -- com.acme.TimerTest"));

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
            text.contains("next: rewind check --sleep-sweep --runtime python -- tests/test_metrics.py"),
            "unexpected scan output:\n{text}"
        );
        assert!(
            text.contains("next: rewind check --sleep-sweep --runtime jvm --junit -- com.acme.FooTest"),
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
            verdict: BisectVerdict::TransitionFound,
            inconclusive_reason: None,
        };
        let req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "com.example.AsyncTest#race".to_string(),
            mode: rewind_core::runner::RunMode::Check,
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
        assert_eq!(next[0], "rewind inspect where qd000001");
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
        assert!(txt.contains("next: rewind inspect where qd000001"));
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
        use rewind_core::sleep_sweep::{
            SleepScaleMode, SleepSite, SleepSweepProbeResult, SleepSweepReport,
        };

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
            baseline_outcome: Some(rewind_core::schema::OutcomeClass::TargetPass),
            discovered_sites: vec![site_orig.clone(), site_never.clone()],
            probes: vec![
                SleepSweepProbeResult {
                    site: site_orig.clone(),
                    mode: SleepScaleMode::ZeroX,
                    fork_from_step: 3,
                    run_id: "probe_orig".to_string(),
                    status: RunStatus::Fail,
                    outcome_class: Some(rewind_core::schema::OutcomeClass::TargetFailure),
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
                    outcome_class: Some(rewind_core::schema::OutcomeClass::TargetFailure),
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
                    outcome_class: Some(rewind_core::schema::OutcomeClass::TargetFailure),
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
            invalid_probes: 0,
            inconclusive: false,
            inconclusive_reason: None,
            outcome_breakdown: rewind_core::schema::OutcomeBreakdown {
                target_pass: 1,
                target_failure: 3,
                ..Default::default()
            },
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

    #[test]
    fn r06_sweep_request_builder_preserves_check_args_flags_and_perturbations() {
        use crate::commands::UnifiedCheckArgs;
        use clap::Parser;
        use rewind_cli_common::commands::CliBackend;

        #[derive(Parser)]
        struct TestCli {
            #[command(flatten)]
            args: UnifiedCheckArgs,
        }

        let dir = tempdir().unwrap();
        let py_script = dir.path().join("sample_target.py");
        fs::write(&py_script, "print('ok')\n").unwrap();
        let store_dir = dir.path().join("store");
        let agent_jar = dir.path().join("fake-agent.jar");
        fs::write(&agent_jar, b"PK").unwrap();
        let cp_dir = dir.path().join("classes");
        fs::create_dir_all(&cp_dir).unwrap();

        // 1. Parse Python check flags with --sweep-env and verify `resolve_target_execution_from_check_args`
        // preserves seed, strategy, max_steps, timeout_virtual, external-io, no_warm_pool, perturbations.
        let parsed_py = TestCli::try_parse_from([
            "check",
            "--sweep-env",
            "--runtime",
            "python",
            "--python",
            "python3",
            "--runner",
            "script",
            "--seed",
            "77",
            "--strategy",
            "pct-sync",
            "--max-steps",
            "54321",
            "--timeout-virtual",
            "12s",
            "--clock-chaos",
            "--tz-chaos",
            "--detect-external-io",
            "--fail-on-external-io",
            "--no-warm-pool",
            "--store",
            store_dir.to_str().unwrap(),
            "--",
            py_script.to_str().unwrap(),
        ])
        .unwrap();

        let py_setup = resolve_target_execution_from_check_args(
            parsed_py.args.runtime,
            &parsed_py.args.check,
            &parsed_py.args.jvm,
            &parsed_py.args.python,
        )
        .unwrap();
        assert_eq!(py_setup.req.seed, 77);
        assert_eq!(py_setup.req.strategy, StrategyKind::PctSync);
        assert_eq!(py_setup.req.max_steps, 54321);
        assert_eq!(py_setup.req.timeout_virtual_ns, 12_000_000_000);
        assert!(py_setup.req.detect_external_io);
        assert!(py_setup.req.fail_on_external_io);
        assert!(py_setup.req.no_warm_pool);
        assert!(py_setup.req.perturbations.clock_chaos);
        assert!(py_setup.req.perturbations.tz_chaos);
        assert_eq!(py_setup.store_dir, store_dir);

        // 2. Parse JVM flags including `--port-isolation`, `--port-range-base`, `--port-range-size`,
        // `--fault-spec`, `--netns`, and `--clock-chaos` across `--sleep-sweep` / `--sweep-queue-delay`,
        // testing `resolve_target_execution_from_check_args` (without netns on non-Linux) and
        // `build_run_request_from_check_and_ctx` (including `netns == true`).
        let parsed_jvm = TestCli::try_parse_from([
            "check",
            "--sleep-sweep",
            "--runtime",
            "jvm",
            "--cp",
            cp_dir.to_str().unwrap(),
            "--agent-jar",
            agent_jar.to_str().unwrap(),
            "--seed",
            "91",
            "--strategy",
            "conflict",
            "--max-steps",
            "12345",
            "--timeout-virtual",
            "9s",
            "--port-isolation",
            "--port-range-base",
            "24000",
            "--port-range-size",
            "32",
            "--fault-spec",
            "http:api.example.com:/v1/orders:1=stream_reset",
            "--clock-chaos",
            "--netns",
            "--no-warm-pool",
            "--",
            "com.example.AppTest#race",
        ])
        .unwrap();

        let mut check_no_netns = parsed_jvm.args.check.clone();
        check_no_netns.netns = false;
        let jvm_setup = resolve_target_execution_from_check_args(
            parsed_jvm.args.runtime,
            &check_no_netns,
            &parsed_jvm.args.jvm,
            &parsed_jvm.args.python,
        )
        .unwrap();
        assert_eq!(jvm_setup.req.seed, 91);
        assert_eq!(jvm_setup.req.strategy, StrategyKind::Conflict);
        assert_eq!(jvm_setup.req.max_steps, 12345);
        assert_eq!(jvm_setup.req.timeout_virtual_ns, 9_000_000_000);
        assert!(jvm_setup.req.port_isolation);
        assert_eq!(jvm_setup.req.port_range_base, Some(24000));
        assert_eq!(jvm_setup.req.port_range_size, Some(32));
        assert!(!jvm_setup.req.perturbations.fault_specs.is_empty());
        assert!(jvm_setup.req.perturbations.clock_chaos);
        assert!(jvm_setup.req.no_warm_pool);

        let backend = JvmBackend {
            extra: parsed_jvm.args.jvm.clone(),
        };
        let mut ctx = backend
            .resolve_for_check(&parsed_jvm.args.check, 9_000_000_000)
            .unwrap();
        ctx.perturbations = parsed_jvm.args.check.try_resolved_perturbations().unwrap();
        let (_, req_with_netns) = build_run_request_from_check_and_ctx(
            &parsed_jvm.args.check,
            ctx,
            Vec::new(),
            60_000,
            9_000_000_000,
            true,
        );
        assert!(req_with_netns.netns);
        assert!(req_with_netns.port_isolation);
        assert_eq!(req_with_netns.port_range_base, Some(24000));
        assert_eq!(req_with_netns.port_range_size, Some(32));
        assert!(!req_with_netns.perturbations.fault_specs.is_empty());
    }

    #[test]
    fn r07_queue_delay_output_and_exit_code_reflect_verdict_and_inconclusive_reason() {
        let report = QueueDelayBisectReport {
            min_delay_ms: 0,
            max_delay_ms: 500,
            min_status: RunStatus::Pass,
            max_status: RunStatus::Pass,
            transition_found: false,
            last_pass_delay_ms: None,
            first_fail_delay_ms: None,
            smallest_flip_delay_ms: None,
            first_fail_run_id: None,
            flip_run_id: None,
            probes_executed: 2,
            verdict: BisectVerdict::Inconclusive,
            inconclusive_reason: Some(
                "endpoint probe at 0ms ended with target_not_reached".to_string(),
            ),
        };
        assert_eq!(bisect_time_exit_code(report.verdict), 2);
        let mut buf = Vec::new();
        write_queue_delay_output(
            &report,
            Path::new("/tmp/store"),
            &["rewind inspect ls".to_string()],
            false,
            &mut buf,
        )
        .unwrap();
        let txt = String::from_utf8(buf).unwrap();
        assert!(txt.contains("verdict=inconclusive"), "txt={txt}");
        assert!(
            txt.contains("inconclusive_reason: endpoint probe at 0ms ended with target_not_reached"),
            "txt={txt}"
        );

        let mut json_buf = Vec::new();
        write_queue_delay_output(
            &report,
            Path::new("/tmp/store"),
            &["rewind inspect ls".to_string()],
            true,
            &mut json_buf,
        )
        .unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["verdict"], "inconclusive");
        assert_eq!(
            val["inconclusiveReason"],
            "endpoint probe at 0ms ended with target_not_reached"
        );
    }

    #[test]
    fn r08_confirm_output_and_exit_code_surface_inconclusive_candidates() {
        use rewind_core::confirm::{
            CandidateKind, CandidatePair, ConfirmedCandidate, ConfirmReport,
        };

        let cand = ConfirmedCandidate {
            candidate: CandidatePair {
                id: "cand0".to_string(),
                kind: CandidateKind::DataRace,
                resource: "shared".to_string(),
                tid_a: "T0".to_string(),
                tid_b: "T1".to_string(),
                step_a: 2,
                step_b: 3,
                loc_a: "App.java:10".to_string(),
                loc_b: "App.java:20".to_string(),
                op_a: "write".to_string(),
                op_b: "read".to_string(),
            },
            status: ConfirmStatus::Inconclusive,
            observed_a_before_b: true,
            observed_b_before_a: true,
            attempts: 3,
            failing_run_id: None,
            failure_kind: Some("harness_error".to_string()),
            failure_message: Some("agent attach failed".to_string()),
        };

        let report = ConfirmReport {
            parent_run_id: "parent01".to_string(),
            total_candidates: 1,
            confirmed_count: 0,
            benign_count: 0,
            inconclusive_count: 1,
            total_attempts: 3,
            candidates: vec![cand],
            failing_run_ids: Vec::new(),
        };
        assert_eq!(confirm_exit_code(&report), 2);

        let next = build_confirm_next_pointers(&report, None);
        let mut buf = Vec::new();
        write_confirm_output(&report, Path::new("/tmp/store"), &next, false, &mut buf).unwrap();
        let txt = String::from_utf8(buf).unwrap();
        assert!(txt.contains("1 inconclusive"), "txt={txt}");
        assert!(
            txt.contains("[inconclusive] cand0 (a<b=true, b<a=true, attempts=3) reason=harness_error (agent attach failed)"),
            "txt={txt}"
        );
    }

    #[test]
    fn carbon_i13_bisect_time_report_exit_code_rejects_all_passed_when_preset_fails() {
        use rewind_core::bisect_time::PresetProbeResult;
        use rewind_core::schema::ClockEpoch;

        let failing_preset_report = BisectTimeReport {
            from_epoch_ms: 0,
            to_epoch_ms: 1000,
            from_status: RunStatus::Pass,
            to_status: RunStatus::Pass,
            transition_found: false,
            last_pass_epoch_ms: None,
            last_pass_utc: None,
            first_fail_epoch_ms: None,
            first_fail_utc: None,
            first_fail_run_id: None,
            probes_executed: 3,
            preset_results: vec![PresetProbeResult {
                preset: ClockEpoch::Y2038,
                epoch_ms: 2_147_483_648_000,
                epoch_utc: "2038-01-19T03:14:08Z".to_string(),
                run_id: "pre1".to_string(),
                status: RunStatus::Fail,
                passed: false,
                pruned: false,
            }],
            verdict: BisectVerdict::AllPassed,
            inconclusive_reason: None,
            outcome_breakdown: Default::default(),
        };
        assert_eq!(bisect_time_report_exit_code(&failing_preset_report), 1);

        let invalid_preset_report = BisectTimeReport {
            preset_results: vec![PresetProbeResult {
                preset: ClockEpoch::Midnight,
                epoch_ms: 0,
                epoch_utc: "2026-01-01T00:00:00Z".to_string(),
                run_id: "pre2".to_string(),
                status: RunStatus::HarnessError,
                passed: false,
                pruned: false,
            }],
            ..failing_preset_report
        };
        assert_eq!(bisect_time_report_exit_code(&invalid_preset_report), 2);
    }

    #[test]
    fn carbon_i14_build_confirm_launch_policy_forwards_recorded_and_cli_options() {
        use rewind_core::schema::{PerturbationConfig, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS};
        let dir = tempdir().unwrap();
        let parent_dir = dir.path();

        let parent = RunRecord {
            format_version: 1,
            run_id: "parent_confirm".into(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.13.18".into(),
            target: "script.py".into(),
            command: vec![
                "unshare".into(),
                "-rn".into(),
                "sh".into(),
                "-c".into(),
                "exec \"$@\"".into(),
                "_".into(),
                "/usr/bin/python3".into(),
                "script.py".into(),
            ],
            inputs_hash: "sha256:00".into(),
            strategy: StrategyKind::Pct,
            seed: 1,
            depth: 2,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 5,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:ev".into(),
            failure: None,
            started_at_utc: String::new(),
            duration_ms: 1,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".into(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.into(),
            locale: DEFAULT_LOCALE.into(),
            replayable: Some(true),
            unmanaged_threads_observed: None,
            unmanaged_thread_names: None,
            target_reached: Some(true),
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
                target_kind: Some("script".into()),
                preempt_on: Some("line".into()),
                ..Default::default()
            },
        };
        let jvm = JvmCliExtra::default();
        let py = PythonCliExtra::default();
        let params = ConfirmParams {
            run_id: "parent_confirm",
            attempts: 4,
            runtime: RuntimeChoice::Auto,
            store: None,
            json: false,
            port_isolation: true,
            port_range_base: Some(25_000),
            port_range_size: Some(32),
            netns: false,
            no_warm_pool: false,
            jvm: &jvm,
            python: &py,
        };
        let policy = build_confirm_launch_policy(
            &parent,
            parent_dir,
            RuntimeKind::Python,
            "pytest",
            "shared-op",
            &params,
        );
        assert_eq!(policy.target_kind.as_deref(), Some("script"));
        assert_eq!(policy.preempt_on.as_deref(), Some("line"));
        assert!(policy.port_isolation);
        assert_eq!(policy.port_range_base, Some(25_000));
        assert_eq!(policy.port_range_size, Some(32));
        assert!(policy.netns);
        assert!(policy.no_warm_pool);
    }

    #[test]
    fn sweep_env_exit_code_returns_2_when_execution_is_invalid() {
        use rewind_core::schema::{OutcomeBreakdown, OutcomeClass};
        use rewind_core::sweep_env::{EnvFactorKind, EnvFactorResult};

        let mut ok_report = SweepEnvReport {
            baseline_run_id: "b1".into(),
            baseline_status: RunStatus::Pass,
            baseline_outcome: Some(OutcomeClass::TargetPass),
            manifest_used: true,
            factors_tested: Vec::new(),
            flipping_factors: Vec::new(),
            retained_run_ids: vec!["b1".into()],
            inconclusive: false,
            inconclusive_reason: None,
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 1,
                ..Default::default()
            },
        };
        assert_eq!(sweep_env_exit_code(&ok_report), 0);

        let flip = EnvFactorResult {
            factor: EnvFactorKind::Locale,
            value: "tr_TR.UTF-8".into(),
            observed_in_manifest: true,
            run_id: "p1".into(),
            status: RunStatus::Fail,
            outcome_class: Some(OutcomeClass::TargetFailure),
            flipped: true,
            pruned: false,
            failure_message: Some("boom".into()),
        };
        ok_report.flipping_factors.push(flip);
        assert_eq!(sweep_env_exit_code(&ok_report), 1);

        let invalid_baseline = SweepEnvReport {
            baseline_run_id: "b2".into(),
            baseline_status: RunStatus::Pass,
            baseline_outcome: Some(OutcomeClass::TargetNotReached),
            manifest_used: false,
            factors_tested: Vec::new(),
            flipping_factors: Vec::new(),
            retained_run_ids: vec!["b2".into()],
            inconclusive: true,
            inconclusive_reason: Some("baseline failed".into()),
            outcome_breakdown: OutcomeBreakdown {
                target_not_reached: 1,
                ..Default::default()
            },
        };
        assert_eq!(sweep_env_exit_code(&invalid_baseline), 2);

        // Confirmed valid flip takes exit 1 even if an unrelated factor probe was invalid, while
        // any invalid execution with no confirmed flip returns inconclusive exit 2 (never 0).
        ok_report.inconclusive = true;
        ok_report.outcome_breakdown.harness_error = 1;
        assert_eq!(sweep_env_exit_code(&ok_report), 1);

        ok_report.flipping_factors.clear();
        assert_eq!(sweep_env_exit_code(&ok_report), 2);
    }

    #[test]
    fn bisect_time_persists_clock_epoch_ms_for_replay_fork_and_prove() {
        use clap::Parser;
        use rewind_cli_common::commands::{
            execute_fork_with_backend, execute_replay_with_backend,
        };
        use rewind_core::prove::{prove_perturbation_causation, ProofVerdict, ProveConfig};
        use rewind_core::runner::{WorkerAdapter, WorkerCommand};

        #[derive(Parser)]
        struct WrapFork {
            #[command(flatten)]
            args: rewind_cli_common::cli::ForkArgs,
        }
        #[derive(Parser)]
        struct WrapReplay {
            #[command(flatten)]
            args: rewind_cli_common::cli::ReplayArgs,
        }

        let dir = tempdir().unwrap();
        let store_dir = dir.path().join("runs");
        let store = RunStore::new(store_dir.clone());

        struct ThresholdEpochAdapter;
        impl WorkerAdapter for ThresholdEpochAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(os.environ["REWIND_CONFIG"]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
seed = int(cfg["seed"])
ev = json.dumps({"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}, separators=(",", ":")) + "\n"
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    out.write(ev)
data = bytearray(b"RWND") + (1).to_bytes(2, "little") + (0).to_bytes(2, "little") + seed.to_bytes(8, "little") + bytes([0, 0])
with open(os.path.join(run_dir, "schedule.bin"), "wb") as f:
    f.write(data)
epoch_ms = int(os.environ.get("REWIND_CLOCK_EPOCH_MS", "0") or "0")
if epoch_ms >= 1750000000000:
    with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
        json.dump({"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"expired cert","step":1,"thread":"T0","location":None,"deadlock":None,"divergence":None}}, out)
    sys.exit(1)
else:
    with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
        json.dump({"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":None}, out)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct AdapterBackend;
        impl CliBackend for AdapterBackend {
            fn tool_name(&self) -> &'static str {
                "rewind"
            }
            fn resolve_for_check(
                &self,
                _args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                unreachable!()
            }
            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(ThresholdEpochAdapter),
                    "script".to_string(),
                    "line".to_string(),
                ))
            }
        }

        let base_req = RunRequest {
            runtime: RuntimeKind::Python,
            target: "cert.py::test_expiry".to_string(),
            mode: rewind_core::runner::RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:00".to_string(),
            runtime_version: "3.12.0".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "script".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: rewind_core::schema::PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: 30_000,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: Default::default(),
            no_warm_pool: true,
        };
        let cfg = BisectTimeConfig {
            from_epoch_ms: 1_700_000_000_000,
            to_epoch_ms: 1_800_000_000_000,
            tolerance_ms: 86_400_000,
            probe_presets: false,
            presets: Vec::new(),
        };
        let bt = execute_bisect_time(&store, &ThresholdEpochAdapter, &base_req, &cfg).unwrap();
        assert_eq!(bt.verdict, BisectVerdict::TransitionFound);
        let fail_id = bt.first_fail_run_id.clone().unwrap();
        let next = build_bisect_time_next_pointers(&bt, Some(&store_dir));
        assert!(next.iter().any(|n| n.starts_with(&format!("rewind prove {fail_id}"))));

        let (fail_rec, fail_dir) = store.read_run_record(&fail_id).unwrap();
        assert!(fail_rec.perturbations.clock_epoch_ms.is_some());
        assert_eq!(
            fail_rec.perturbations.clock_epoch_ms,
            bt.first_fail_epoch_ms
        );

        let replay_args = WrapReplay::try_parse_from(["replay", &fail_id]).unwrap().args;
        let replay_out = execute_replay_with_backend(
            &replay_args,
            &AdapterBackend,
            &store,
            &fail_rec,
            fail_dir.clone(),
        )
        .unwrap();
        assert_eq!(replay_out.run.status, RunStatus::Fail);
        assert_eq!(
            replay_out.run.perturbations.clock_epoch_ms,
            fail_rec.perturbations.clock_epoch_ms
        );

        let fork_args = WrapFork::try_parse_from(["fork", &fail_id, "0", "--seed", "9"])
            .unwrap()
            .args;
        let fork_out = execute_fork_with_backend(
            &fork_args,
            &AdapterBackend,
            &store,
            &fail_rec,
            fail_dir,
            0,
        )
        .unwrap();
        assert_eq!(fork_out.run.status, RunStatus::Fail);
        assert_eq!(
            fork_out.run.perturbations.clock_epoch_ms,
            fail_rec.perturbations.clock_epoch_ms
        );

        let proof = prove_perturbation_causation(
            &store,
            &ThresholdEpochAdapter,
            &fail_id,
            &ProveConfig::default(),
        )
        .unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenPerturbationCausal, "{}", proof.explanation);
        assert_eq!(proof.factor.as_ref().unwrap().name, "clockEpochMs");
    }

    #[test]
    fn queue_delay_sweep_cli_rejects_python_target_and_pruned_outputs_omit_deleted_ids() {
        use clap::Parser;
        use rewind_core::bisect_time::PresetProbeResult;
        use rewind_core::schema::ClockEpoch;
        use rewind_core::sweep_env::{EnvFactorKind, EnvFactorResult};

        let dir = tempdir().unwrap();
        let py_script = dir.path().join("sample_target.py");
        std::fs::write(&py_script, "print('ok')\n").unwrap();
        let mut py = PythonCliExtra::default();
        py.python = Some(PathBuf::from("python3"));
        py.runner = rewindpy_cli::project::RunnerMode::Script;
        let jvm = JvmCliExtra::default();

        let check_args = build_check_args(
            vec![py_script.to_string_lossy().into_owned()],
            Some(dir.path().join("runs")),
            0,
            CliStrategy::Pct,
            1000,
            "10s".to_string(),
        );
        let sweep_err = handle_queue_delay_sweep(&QueueDelaySweepParams {
            queue_delay_min_ms: 0,
            queue_delay_max_ms: 50,
            tolerance_ms: 1,
            runtime: RuntimeChoice::Python,
            check: &check_args,
            jvm: &jvm,
            python: &py,
        })
        .unwrap_err()
        .to_string();
        assert!(
            sweep_err.contains("JVM runtime") && sweep_err.contains("python"),
            "unexpected error: {sweep_err}"
        );

        #[derive(Parser)]
        struct WrapBisect {
            #[command(flatten)]
            args: BisectTimeArgs,
        }
        let bt_args = WrapBisect::try_parse_from([
            "time",
            "--queue-delay",
            "--runtime",
            "python",
            "--python",
            "python3",
            "--runner",
            "script",
            "--",
            py_script.to_str().unwrap(),
        ])
        .unwrap()
        .args;
        let bt_err = handle_bisect_time(&bt_args).unwrap_err().to_string();
        assert!(
            bt_err.contains("JVM runtime") && bt_err.contains("python"),
            "unexpected error: {bt_err}"
        );

        // Human & JSON output render `<pruned>` and omit deleted IDs for pruned entries.
        let bt_report = BisectTimeReport {
            from_epoch_ms: 0,
            to_epoch_ms: 1000,
            from_status: RunStatus::Pass,
            to_status: RunStatus::Pass,
            transition_found: false,
            last_pass_epoch_ms: Some(1000),
            last_pass_utc: Some(format_epoch_utc(1000)),
            first_fail_epoch_ms: None,
            first_fail_utc: None,
            first_fail_run_id: None,
            probes_executed: 3,
            preset_results: vec![PresetProbeResult {
                preset: ClockEpoch::Midnight,
                epoch_ms: 0,
                epoch_utc: "2026-01-01T00:00:00Z".to_string(),
                run_id: String::new(),
                status: RunStatus::Pass,
                passed: true,
                pruned: true,
            }],
            verdict: BisectVerdict::AllPassed,
            inconclusive_reason: None,
            outcome_breakdown: Default::default(),
        };
        let mut bt_out = Vec::new();
        write_bisect_time_output(&bt_report, Path::new("/tmp/store"), &[], false, &mut bt_out)
            .unwrap();
        let bt_txt = String::from_utf8(bt_out).unwrap();
        assert!(bt_txt.contains("run_id=<pruned>"), "bt_txt={bt_txt}");

        let env_report = SweepEnvReport {
            baseline_run_id: "b1".into(),
            baseline_status: RunStatus::Pass,
            baseline_outcome: None,
            manifest_used: false,
            factors_tested: vec![EnvFactorResult {
                factor: EnvFactorKind::Timezone,
                value: "Asia/Tokyo".into(),
                observed_in_manifest: false,
                run_id: String::new(),
                status: RunStatus::Pass,
                outcome_class: None,
                flipped: false,
                pruned: true,
                failure_message: None,
            }],
            flipping_factors: Vec::new(),
            retained_run_ids: vec!["b1".into()],
            inconclusive: false,
            inconclusive_reason: None,
            outcome_breakdown: Default::default(),
        };
        let mut env_out = Vec::new();
        write_sweep_env_output(&env_report, Path::new("/tmp/store"), &[], false, &mut env_out)
            .unwrap();
        let env_txt = String::from_utf8(env_out).unwrap();
        assert!(env_txt.contains("run=<pruned>"), "env_txt={env_txt}");
    }

    #[test]
    fn ah_rust_01_sleep_sweep_exit_code_and_invalid_probe_output() {
        use rewind_core::schema::{OutcomeBreakdown, OutcomeClass};
        use rewind_core::sleep_sweep::{
            SleepScaleMode, SleepSite, SleepSweepProbeResult, SleepSweepReport,
        };

        let site = SleepSite {
            step: 2,
            loc: "App.java:10".to_string(),
            op: "Thread.sleep".to_string(),
            tid: "T0".to_string(),
            delta_ns: Some(1_000_000),
            detail: String::new(),
        };

        // 1. Inconclusive when baseline passed, no flipping sites, and invalid probes exist -> exit 2.
        let report_inc = SleepSweepReport {
            baseline_run_id: "b1".into(),
            baseline_status: RunStatus::Pass,
            baseline_outcome: Some(OutcomeClass::TargetPass),
            discovered_sites: vec![site.clone()],
            probes: vec![SleepSweepProbeResult {
                site: site.clone(),
                mode: SleepScaleMode::ZeroX,
                fork_from_step: 1,
                run_id: "p1".into(),
                status: RunStatus::HarnessError,
                outcome_class: Some(OutcomeClass::HarnessError),
                flipped: false,
                failure_message: Some("agent missing".into()),
                perturbation_induced: None,
                perturbation_kind: None,
                signature_matched: None,
                seed: None,
                timing_margin_ns: None,
            }],
            flipping_sites: Vec::new(),
            retained_run_ids: vec!["b1".into(), "p1".into()],
            perturbation_induced_flips: 0,
            original_race_flips: 0,
            signature_matched_runs: 0,
            unmatched_failures: 0,
            invalid_probes: 1,
            inconclusive: true,
            inconclusive_reason: Some("probe [0x] @ App.java:10 ended with harness_error".into()),
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 1,
                harness_error: 1,
                ..Default::default()
            },
        };
        assert_eq!(sleep_sweep_exit_code(&report_inc), 2);
        let mut txt_buf = Vec::new();
        write_sleep_sweep_output(&report_inc, Path::new("/tmp/store"), &[], false, &mut txt_buf)
            .unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(txt.contains("invalid_probes=1 inconclusive=true"), "{txt}");
        assert!(txt.contains("inconclusive_reason:"), "{txt}");
        assert!(txt.contains("[invalid_outcome:harness_error]"), "{txt}");

        // 2. Invalid baseline -> exit 2.
        let mut report_bad_base = report_inc.clone();
        report_bad_base.baseline_status = RunStatus::HarnessError;
        report_bad_base.baseline_outcome = Some(OutcomeClass::HarnessError);
        assert_eq!(sleep_sweep_exit_code(&report_bad_base), 2);

        // 3. Clean pass with 0 invalid probes -> exit 0.
        let report_clean = SleepSweepReport {
            baseline_run_id: "b1".into(),
            baseline_status: RunStatus::Pass,
            baseline_outcome: Some(OutcomeClass::TargetPass),
            discovered_sites: vec![site],
            probes: Vec::new(),
            flipping_sites: Vec::new(),
            retained_run_ids: vec!["b1".into()],
            perturbation_induced_flips: 0,
            original_race_flips: 0,
            signature_matched_runs: 0,
            unmatched_failures: 0,
            invalid_probes: 0,
            inconclusive: false,
            inconclusive_reason: None,
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 1,
                ..Default::default()
            },
        };
        assert_eq!(sleep_sweep_exit_code(&report_clean), 0);
    }
}
