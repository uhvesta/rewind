use crate::cli::{
    parse_duration_ns, resolve_wall_timeout_ms, AuditBytecodeArgs, CheckArgs, CliCommand,
    CliStrategy, EventsArgs, ForkArgs, ForkSweepArgs, LsArgs, ReplayArgs, RewindCli,
    SliceCrashArgs,
};
use anyhow::Result;
use clap::Args;
use rewind_core::analysis::{analyze_failure, recommended_verify_seeds, AnalysisResult};
use rewind_core::cluster::{cluster_runs, ClusterReport};
use rewind_core::events::format_event_summary;
use rewind_core::exhaustive::{execute_exhaustive_check, ExhaustiveConfig, ExhaustiveReport};
use rewind_core::fork_sweep::{execute_fork_sweep, ForkSweepConfig, ForkSweepResult};
use rewind_core::guided::{execute_guided_check, GuidedReport};
use rewind_core::runner::{
    execute_check_batch_report, execute_single_run, find_prior_failing_runs,
    resolve_fork_parent_steps, validate_fork_from_step, write_junit_xml, CheckBatchProvenance,
    CheckBatchResult, RunMode, RunRequest, WorkerAdapter, DETERMINISTIC_PORTFOLIO,
};
use rewind_core::schema::{
    classify_outcome, CanonicalEvent, EventKind, OutcomeBreakdown, OutcomeClass,
    PerturbationConfig, RunRecord, RunStatus, RuntimeKind, StrategyKind, DEFAULT_LOCALE,
    DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::{resolve_store_dir, RunStore};
use rewind_core::why_no_repro::{build_why_no_repro_from_batch, WhyNoReproReport};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

pub struct ResolvedRunContext {
    pub runtime: RuntimeKind,
    pub runtime_version: String,
    pub target: String,
    pub target_kind: String,
    pub preempt_on: String,
    pub inputs_hash: String,
    pub virtual_cpus: u32,
    pub timezone: String,
    pub locale: String,
    pub perturbations: PerturbationConfig,
    pub adapter: Box<dyn WorkerAdapter>,
}

pub struct ExistingRunContext {
    pub adapter: Box<dyn WorkerAdapter>,
    pub target_kind: String,
    pub preempt_on: String,
    pub inputs_hash: Option<String>,
    pub runtime_version: Option<String>,
}

pub use rewind_core::runner::{
    load_recorded_launch_policy, maybe_wrap_launch_policy_adapter, strip_netns_command_wrapper,
    RecordedLaunchPolicy,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputsDrift {
    pub parent_inputs_hash: String,
    pub current_inputs_hash: String,
}

pub fn detect_inputs_drift(parent_hash: &str, current_hash: &str) -> Option<InputsDrift> {
    if !parent_hash.is_empty() && !current_hash.is_empty() && parent_hash != current_hash {
        Some(InputsDrift {
            parent_inputs_hash: parent_hash.to_string(),
            current_inputs_hash: current_hash.to_string(),
        })
    } else {
        None
    }
}

pub trait CliBackend {
    fn tool_name(&self) -> &'static str;

    fn resolve_for_check(
        &self,
        args: &CheckArgs,
        timeout_virtual_ns: u64,
    ) -> Result<ResolvedRunContext>;

    fn resolve_for_existing(&self, record: &RunRecord) -> Result<(Box<dyn WorkerAdapter>, String, String)>;

    fn resolve_for_existing_detailed(&self, record: &RunRecord) -> Result<ExistingRunContext> {
        let (adapter, target_kind, preempt_on) = self.resolve_for_existing(record)?;
        Ok(ExistingRunContext {
            adapter,
            target_kind,
            preempt_on,
            inputs_hash: None,
            runtime_version: None,
        })
    }
}

fn unmanaged_block_ms_from_env() -> u64 {
    std::env::var("REWIND_UNMANAGED_BLOCK_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(2000)
}

fn resolve_unmanaged_block_ms(recorded: Option<u64>) -> u64 {
    std::env::var("REWIND_UNMANAGED_BLOCK_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or(recorded)
        .unwrap_or(2000)
}

fn command_wants_json(cmd: &CliCommand) -> bool {
    match cmd {
        CliCommand::Check(args) => args.json,
        CliCommand::Replay(args) => args.json,
        CliCommand::Fork(args) => args.json,
        CliCommand::ForkSweep(args) => args.json,
        CliCommand::Events(args) => args.json,
        CliCommand::Ls(args) => args.json,
        CliCommand::AuditBytecode(args) => args.json,
        CliCommand::SliceCrash(args) => args.json,
    }
}

pub fn run_cli<E: Args>(cli: RewindCli<E>, backend: &dyn CliBackend) -> i32 {
    let json_mode = command_wants_json(&cli.command);
    match dispatch(cli.command, backend) {
        Ok(code) => code,
        Err(err) => {
            if json_mode {
                let payload = serde_json::json!({
                    "error": {
                        "kind": "error",
                        "message": format!("{err:#}"),
                    },
                    "next": [],
                });
                if let Ok(rendered) = serde_json::to_string_pretty(&payload) {
                    let stdout = std::io::stdout();
                    let mut out = stdout.lock();
                    let _ = write_line_ignoring_broken_pipe(&mut out, format_args!("{rendered}"));
                    let _ = flush_ignoring_broken_pipe(&mut out);
                }
            }
            eprintln!("error: {err:#}");
            1
        }
    }
}

fn dispatch(cmd: CliCommand, backend: &dyn CliBackend) -> Result<i32> {
    match cmd {
        CliCommand::Check(args) => handle_check(&args, backend),
        CliCommand::Replay(args) => handle_replay(&args, backend),
        CliCommand::Fork(args) => handle_fork(&args, backend),
        CliCommand::ForkSweep(args) => handle_fork_sweep(&args, backend),
        CliCommand::Events(args) => handle_events(&args),
        CliCommand::Ls(args) => handle_ls(&args),
        CliCommand::AuditBytecode(args) => handle_audit_bytecode(&args),
        CliCommand::SliceCrash(args) => handle_slice_crash(&args),
    }
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

pub const CHECK_JSON_MAX_RUNS: usize = 20;

fn strip_command_field(mut val: serde_json::Value) -> serde_json::Value {
    if let Some(obj) = val.as_object_mut() {
        obj.remove("command");
    }
    val
}

fn strip_command_from_array(arr: &mut [serde_json::Value]) {
    for item in arr.iter_mut() {
        if let Some(obj) = item.as_object_mut() {
            obj.remove("command");
        }
    }
}

pub fn compact_run_record_json(rec: &RunRecord) -> serde_json::Value {
    match serde_json::to_value(rec) {
        Ok(val) => strip_command_field(val),
        Err(_) => serde_json::Value::Null,
    }
}

pub fn compact_run_slice_json<R: std::borrow::Borrow<RunRecord>>(
    runs: &[R],
    max_runs: usize,
) -> (Vec<serde_json::Value>, usize, bool) {
    let total = runs.len();
    let truncated = total > max_runs;
    let compacted = runs
        .iter()
        .take(max_runs)
        .map(|r| compact_run_record_json(r.borrow()))
        .collect();
    (compacted, total, truncated)
}

pub fn apply_events_limit(
    events: &mut Vec<CanonicalEvent>,
    limit: Option<usize>,
) -> Option<usize> {
    if let Some(limit) = limit {
        if events.len() > limit {
            let total = events.len();
            events.truncate(limit);
            return Some(total);
        }
    }
    None
}

pub fn compact_exhaustive_json(ex: &ExhaustiveReport) -> serde_json::Value {
    let Ok(mut val) = serde_json::to_value(ex) else {
        return serde_json::Value::Null;
    };
    if let Some(obj) = val.as_object_mut() {
        if let Some(records) = obj.get_mut("records").and_then(serde_json::Value::as_array_mut) {
            let total = records.len();
            if total > CHECK_JSON_MAX_RUNS {
                records.truncate(CHECK_JSON_MAX_RUNS);
                strip_command_from_array(records);
                obj.insert("recordsTotal".to_string(), serde_json::json!(total));
                obj.insert("recordsTruncated".to_string(), serde_json::json!(true));
            } else {
                strip_command_from_array(records);
            }
        }
        if let Some(retained) = obj
            .get_mut("retainedPassing")
            .and_then(serde_json::Value::as_array_mut)
        {
            strip_command_from_array(retained);
        }
        if let Some(failed) = obj
            .get_mut("failedRuns")
            .and_then(serde_json::Value::as_array_mut)
        {
            strip_command_from_array(failed);
        }
    }
    val
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckJsonOutput<'a> {
    total_schedules: usize,
    distinct_schedules: usize,
    zero_step_runs: usize,
    valid_runs: usize,
    passed: usize,
    failed: usize,
    harness_errors: usize,
    outcome_breakdown: OutcomeBreakdown,
    #[serde(skip_serializing_if = "Option::is_none")]
    confidence_bound_95: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recommended_verify_seeds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    step_budget_exhausted_note: Option<String>,
    #[serde(skip_serializing_if = "is_zero_u64")]
    unmanaged_threads_observed: u64,
    first_failure: Option<serde_json::Value>,
    analysis: Option<&'a AnalysisResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exhaustive: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inconclusive_reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guided: Option<&'a GuidedReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clustering: Option<&'a ClusterReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    why_no_repro: Option<WhyNoReproReport>,
    retained_passing: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retained_passing_total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retained_passing_truncated: Option<bool>,
    failed_runs: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_runs_total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_runs_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    harness_error_runs: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness_error_runs_total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness_error_runs_truncated: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    next: Vec<String>,
}

/// Count distinct non-empty `event_hash` values among valid target runs that recorded `steps > 0`.
pub fn count_distinct_schedules(records: &[RunRecord]) -> usize {
    records
        .iter()
        .filter(|r| classify_outcome(r).is_valid_run() && r.steps > 0)
        .map(|r| r.event_hash.as_str())
        .filter(|h| !h.is_empty())
        .collect::<HashSet<&str>>()
        .len()
}

/// Count non-harness-error runs that recorded zero scheduling steps.
pub fn count_zero_step_runs(records: &[RunRecord]) -> usize {
    records
        .iter()
        .filter(|r| classify_outcome(r) != OutcomeClass::HarnessError && r.steps == 0)
        .count()
}

/// F-FRAME-01: `  first: <kind>: <message>` for the first run excluded as an environment failure
/// (e.g. a wall-clock timeout naming the limit, the phase and where the worker was stuck).
pub fn first_environment_failure_line(records: &[RunRecord]) -> Option<String> {
    let rec = records
        .iter()
        .find(|r| classify_outcome(r) == OutcomeClass::EnvironmentFailure)?;
    let f = rec.failure.as_ref()?;
    Some(format!("  first: {}: {}", f.kind, f.message))
}

/// With no valid run and environment failures (wall timeouts, collisions), zero recorded steps say
/// nothing about the managed boundary; the "threads may have run outside" guess would mislead.
pub fn zero_steps_explained_by_environment(breakdown: &OutcomeBreakdown) -> bool {
    breakdown.valid_runs() == 0 && breakdown.environment_failure > 0
}

/// Count runs that failed at the agent/worker harness boundary.
pub fn count_harness_errors(records: &[RunRecord]) -> usize {
    records
        .iter()
        .filter(|r| classify_outcome(r) == OutcomeClass::HarnessError)
        .count()
}

/// Summarize unmanaged thread observations across runs as `(max_count, sorted_unique_names)`.
pub fn summarize_unmanaged_threads(records: &[RunRecord]) -> (u64, Vec<String>) {
    let mut max_count = 0u64;
    let mut names = BTreeSet::new();
    for rec in records {
        if let Some(count) = rec.unmanaged_threads_observed {
            max_count = max_count.max(count);
        }
        if let Some(thread_names) = &rec.unmanaged_thread_names {
            for name in thread_names {
                if !name.is_empty() {
                    names.insert(name.clone());
                }
            }
        }
    }
    (max_count, names.into_iter().collect())
}

fn resolve_jobs(jobs: Option<usize>) -> usize {
    jobs.filter(|&n| n > 0).unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    })
}

pub struct CheckOutcome {
    pub batch: CheckBatchResult,
    pub distinct_schedules: usize,
    pub zero_step_runs: usize,
    pub harness_error_runs: Vec<RunRecord>,
    pub outcome_breakdown: OutcomeBreakdown,
    pub replayed_prior_failures: usize,
    pub replayed_prior_seeds: Vec<u64>,
    /// Calibration run(s) and per-pair prior-failure re-run outcomes of the batch.
    pub provenance: CheckBatchProvenance,
    pub confidence_bound_95: Option<f64>,
    pub recommended_verify_seeds: Option<u64>,
    pub unmanaged_threads_observed: u64,
    pub unmanaged_thread_names: Vec<String>,
    pub analysis: Option<AnalysisResult>,
    pub exhaustive: Option<ExhaustiveReport>,
    pub guided: Option<GuidedReport>,
    pub clustering: Option<ClusterReport>,
    pub why_no_repro: Option<WhyNoReproReport>,
    pub target: String,
}

pub struct ReplayOutcome {
    pub parent_run_id: String,
    pub parent_failure_step: Option<u64>,
    pub parent_replayable: Option<bool>,
    pub run: RunRecord,
    pub identical: bool,
    pub store_dir: PathBuf,
    pub inputs_drift: Option<InputsDrift>,
}

pub struct ForkOutcome {
    pub parent_run_id: String,
    pub from_step: u64,
    pub run: RunRecord,
    pub store_dir: PathBuf,
    pub inputs_drift: Option<InputsDrift>,
}

pub struct ForkSweepOutcome {
    pub result: ForkSweepResult,
    pub store_dir: PathBuf,
}

thread_local! {
    static LAST_EXHAUSTIVE_INCONCLUSIVE_REASON: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Take and clear the inconclusive reason recorded by the most recent `execute_check_with_backend*` call on this thread.
pub fn take_last_exhaustive_inconclusive_reason() -> Option<String> {
    LAST_EXHAUSTIVE_INCONCLUSIVE_REASON.with(|cell| cell.borrow_mut().take())
}

/// Validate Python surgical `--target-bci-set` entries (`file.py:line` or `file.py:line@offset`, comma-separated).
pub fn validate_python_target_bci_set(spec: &str) -> Result<Vec<String>> {
    let mut sites = Vec::new();
    let mut seen = HashSet::new();
    for raw in spec.split(',') {
        let entry = raw.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((file, rest)) = entry.rsplit_once(':') else {
            anyhow::bail!(
                "invalid Python surgical target '{entry}': expected `file.py:line` or `file.py:line@offset`"
            );
        };
        let file = file.trim();
        if file.is_empty() {
            anyhow::bail!(
                "invalid Python surgical target '{entry}': missing file path before `:` (expected `file.py:line` or `file.py:line@offset`)"
            );
        }
        let (line_str, opt_offset) = match rest.split_once('@') {
            Some((l, off)) => (l, Some(off)),
            None => (rest, None),
        };
        let line: u32 = line_str.parse().map_err(|_| {
            anyhow::anyhow!(
                "invalid Python surgical target '{entry}': line number '{line_str}' must be a positive integer (`file.py:line` or `file.py:line@offset`)"
            )
        })?;
        if line == 0 {
            anyhow::bail!(
                "invalid Python surgical target '{entry}': line number must be > 0 (`file.py:line` or `file.py:line@offset`)"
            );
        }
        let normalized = if let Some(off_str) = opt_offset {
            let offset: u32 = off_str.parse().map_err(|_| {
                anyhow::anyhow!(
                    "invalid Python surgical target '{entry}': bytecode offset '{off_str}' must be a non-negative integer (`file.py:line@offset`)"
                )
            })?;
            format!("{file}:{line}@{offset}")
        } else {
            format!("{file}:{line}")
        };
        if seen.insert(normalized.clone()) {
            sites.push(normalized);
        }
    }
    if sites.is_empty() {
        anyhow::bail!(
            "--target-bci-set for Python must contain at least one `file.py:line[@offset]` site"
        );
    }
    Ok(sites)
}

/// Infer a Python interpreter CLI flag (`("--venv", path)` or `("--python", path)`) from a recorded run's `command[0]`.
pub fn infer_python_flag_from_records(records: &[RunRecord]) -> Option<(&'static str, String)> {
    let cmd0 = records
        .iter()
        .filter(|r| r.runtime == RuntimeKind::Python)
        .find_map(|r| strip_netns_command_wrapper(&r.command).0.first())?;
    let path = Path::new(cmd0);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if file_name.starts_with("python") {
        if let Some(parent) = path.parent() {
            let bin_or_scripts = parent
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if bin_or_scripts == "bin" || bin_or_scripts.eq_ignore_ascii_case("Scripts") {
                if let Some(venv) = parent.parent() {
                    if venv.join("pyvenv.cfg").is_file() {
                        return Some(("--venv", venv.to_string_lossy().into_owned()));
                    }
                }
            }
        }
    }
    if !cmd0.is_empty() && cmd0 != "python" && cmd0 != "python3" {
        return Some(("--python", cmd0.clone()));
    }
    None
}

fn shell_quote_if_needed(val: &str) -> String {
    let safe = !val.is_empty()
        && val
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'@'));
    if safe {
        val.to_string()
    } else {
        format!("'{}'", val.replace('\'', "'\\''"))
    }
}

fn rewrite_next_command_flags(
    cmd: &str,
    runtime: RuntimeKind,
    store: Option<&Path>,
    jobs: Option<usize>,
    python_flag: Option<(&str, &str)>,
) -> String {
    let is_check = cmd.starts_with("rewind check ");
    let is_why = cmd.starts_with("rewind inspect why-no-repro");
    let is_triage = cmd.starts_with("rewind triage");
    if !is_check && !is_why && !is_triage {
        return cmd.to_string();
    }

    let mut extra = Vec::new();
    if runtime == RuntimeKind::Python && (is_check || is_triage) {
        if !cmd.contains("--runtime ") && !cmd.contains("--runtime=") {
            extra.push("--runtime python".to_string());
        }
        if let Some((flag, val)) = python_flag {
            if !cmd.contains("--venv ") && !cmd.contains("--python ") {
                extra.push(format!("{flag} {}", shell_quote_if_needed(val)));
            }
        }
    }
    if let Some(st) = store {
        if !cmd.contains("--store ") {
            extra.push(format!(
                "--store {}",
                shell_quote_if_needed(&st.to_string_lossy())
            ));
        }
    }
    if is_check {
        if let Some(j) = jobs {
            if !cmd.contains("--jobs ") {
                extra.push(format!("--jobs {j}"));
            }
        }
    }

    if extra.is_empty() {
        return cmd.to_string();
    }
    let suffix = extra.join(" ");
    if let Some(idx) = cmd.find(" -- ") {
        let (head, tail) = cmd.split_at(idx);
        format!("{head} {suffix}{tail}")
    } else {
        format!("{cmd} {suffix}")
    }
}

/// Normalize a `WhyNoReproReport` for runtime-specific labels and CLI next-pointer flags.
pub fn normalize_why_no_repro_report(
    report: &mut WhyNoReproReport,
    runtime: RuntimeKind,
    store: Option<&Path>,
    jobs: Option<usize>,
    python_flag: Option<(&str, &str)>,
) {
    if runtime == RuntimeKind::Python {
        for diag in &mut report.diagnostics {
            if diag.key == "environment" {
                diag.summary = diag.summary.replace("jdk=", "python=");
            }
        }
    }
    for cmd in &mut report.next_commands {
        *cmd = rewrite_next_command_flags(cmd, runtime, store, jobs, python_flag);
    }
    for diag in &mut report.diagnostics {
        diag.next = rewrite_next_command_flags(&diag.next, runtime, store, jobs, python_flag);
    }
}

pub fn execute_check_with_backend(
    args: &CheckArgs,
    backend: &dyn CliBackend,
) -> Result<CheckOutcome> {
    execute_check_with_backend_for_signature(args, backend, None)
}

/// Run a check batch. With a non-empty `expected_signature`, the decidingStep analysis runs on
/// the first target failure that matches it, and is skipped when no failure matches (analysing a
/// different failure would localize the wrong bug); without one, on the first failed run.
pub fn execute_check_with_backend_for_signature(
    args: &CheckArgs,
    backend: &dyn CliBackend,
    expected_signature: Option<&rewind_core::schema::ExpectedSignature>,
) -> Result<CheckOutcome> {
    LAST_EXHAUSTIVE_INCONCLUSIVE_REASON.with(|cell| *cell.borrow_mut() = None);
    crate::cli::validate_cli_strategy(
        args.strategy,
        args.perturbations.target_bci_set.as_deref(),
    )?;
    let timeout_virtual_ns = parse_duration_ns(&args.timeout_virtual)?;
    let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;
    let effective_args = args.with_resolved_perturbations();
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
    let mut ctx = backend.resolve_for_check(&effective_args, timeout_virtual_ns)?;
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
    // Never run (and report "passed") with a perturbation or flag the runtime does not implement.
    rewind_core::prng::perturbation_caps::enforce_request_capabilities(
        &mut ctx.perturbations,
        effective_args.port_isolation,
        ctx.runtime,
        effective_args.all_deterministic,
    )?;
    let store = RunStore::new(resolve_store_dir(effective_args.store.as_deref()));
    let jobs = resolve_jobs(effective_args.jobs);

    let fault_inject: Vec<String> = effective_args
        .fault_inject
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let template_req = RunRequest {
        runtime: ctx.runtime,
        target: ctx.target.clone(),
        mode: RunMode::Check,
        strategy: effective_args.strategy.into(),
        seed: effective_args.seed,
        depth: effective_args.depth,
        max_steps: effective_args.max_steps,
        timeout_virtual_ns,
        debug: effective_args.debug,
        inputs_hash: ctx.inputs_hash,
        runtime_version: ctx.runtime_version,
        unmanaged_block_ms: unmanaged_block_ms_from_env(),
        target_kind: ctx.target_kind,
        preempt_on: ctx.preempt_on,
        detect_external_io: effective_args.detect_external_io,
        fail_on_external_io: effective_args.fail_on_external_io,
        fault_inject,
        granularity: effective_args.granularity.as_str().to_string(),
        virtual_cpus: if ctx.virtual_cpus == 0 {
            DEFAULT_VIRTUAL_CPUS
        } else {
            ctx.virtual_cpus
        },
        timezone: crate::cli::effective_timezone_for_clock_epoch(
            &ctx.timezone,
            ctx.perturbations.clock_epoch,
        ),
        locale: if ctx.locale.is_empty() {
            DEFAULT_LOCALE.to_string()
        } else {
            ctx.locale
        },
        perturbations: ctx.perturbations,
        pct_horizon: None,
        conflict_sites,
        first_concurrent_step: None,
        last_concurrent_step: None,
        pass_fast: false,
        no_cache: effective_args.no_cache,
        wall_timeout_ms,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: effective_args.port_isolation,
        port_range_base: effective_args.port_range_base,
        port_range_size: effective_args.port_range_size,
        netns: effective_args.netns,
        snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
        no_warm_pool: effective_args.no_warm_pool,
    };

    let (mut batch, exhaustive, guided, replayed_prior_failures, replayed_prior_seeds, provenance) =
        if matches!(
            effective_args.strategy,
            CliStrategy::Exhaustive
        ) {
            // `--seeds` is the exhaustive run budget. The 256-run default for an omitted
            // `--seeds` is applied at parse time (`CheckArgs::apply_seeds_source`), so a typed
            // `--seeds 50` is honoured here.
            let cfg = ExhaustiveConfig {
                max_preemptions: effective_args.max_preemptions,
                max_runs: effective_args.seeds as usize,
                keep_passing: effective_args.keep_passing,
                jobs: Some(jobs),
                branch_probe_seeds: 4,
            };
            let rep = execute_exhaustive_check(&store, ctx.adapter.as_ref(), &template_req, &cfg)?;
            let batch = CheckBatchResult {
                records: rep.records.clone(),
                retained_passing: rep.retained_passing.clone(),
                failed_runs: rep.failed_runs.clone(),
            };
            (batch, Some(rep), None, 0, Vec::new(), CheckBatchProvenance::default())
        } else if effective_args.strategy == CliStrategy::Guided {
            let rep = execute_guided_check(
                &store,
                ctx.adapter.as_ref(),
                &template_req,
                effective_args.seeds,
                effective_args.keep_passing,
            )?;
            let batch = CheckBatchResult {
                records: rep.records.clone(),
                retained_passing: rep.retained_passing.clone(),
                failed_runs: rep.failed_runs.clone(),
            };
            (batch, None, Some(rep), 0, Vec::new(), CheckBatchProvenance::default())
        } else {
            let portfolio = if effective_args.uses_deterministic_portfolio() {
                Some(DETERMINISTIC_PORTFOLIO)
            } else {
                None
            };

            let should_replay_prior = effective_args.replay_failures_first.unwrap_or(true)
                && (effective_args.seeds > 1
                    || effective_args.replay_failures_first == Some(true));

            let prior_runs = if should_replay_prior {
                find_prior_failing_runs(
                    &store,
                    ctx.runtime,
                    &ctx.target,
                    effective_args.seeds as usize,
                )?
            } else {
                Vec::new()
            };
            let report = execute_check_batch_report(
                &store,
                ctx.adapter.as_ref(),
                &template_req,
                effective_args.seeds,
                Some(jobs),
                effective_args.keep_passing,
                portfolio,
                &prior_runs,
            )?;
            let replayed_count = report.provenance.prior_failure_reruns.len();
            let replayed_seeds: Vec<u64> = report
                .provenance
                .prior_failure_reruns
                .iter()
                .map(|r| r.seed)
                .collect();
            (
                report.batch,
                None,
                None,
                replayed_count,
                replayed_seeds,
                report.provenance,
            )
        };

    if let Some(junit_path) = &args.junit_xml {
        write_junit_xml(junit_path, &ctx.target, &batch.records)?;
    }

    let analysis_run = match expected_signature.filter(|s| !s.is_empty()) {
        Some(sig) => batch.failed_runs.iter().find(|r| {
            classify_outcome(r) == OutcomeClass::TargetFailure && sig.matches_run(r)
        }),
        None => batch
            .failed_runs
            .iter()
            .find(|r| classify_outcome(r) == OutcomeClass::TargetFailure)
            .or_else(|| batch.failed_runs.first()),
    };
    if effective_args.keep_passing >= 1
        && analysis_run.is_some()
        && !batch.retained_passing.is_empty()
    {
        let has_retained_events = batch.retained_passing.iter().any(|r| {
            store.resolve_run(&r.run_id).is_ok_and(|(_, dir)| {
                let ev = dir.join("events.jsonl");
                ev.is_file() && std::fs::metadata(&ev).is_ok_and(|m| m.len() > 0)
            })
        });
        if !has_retained_events {
            let first_pass = batch.retained_passing[0].clone();
            let mut baseline_req = template_req.clone();
            baseline_req.seed = first_pass.seed;
            baseline_req.strategy = first_pass.strategy;
            baseline_req.pass_fast = false;
            baseline_req.no_cache = true;
            if let Ok(re_rec) = execute_single_run(&store, ctx.adapter.as_ref(), &baseline_req) {
                if classify_outcome(&re_rec) == OutcomeClass::TargetPass {
                    batch.retained_passing[0] = re_rec;
                }
            }
        }
    }
    let analysis = if !args.no_analyze {
        if let Some(fail_rec) = analysis_run {
            let skip_schedule_analysis = matches!(
                fail_rec.failure.as_ref().map(|f| f.kind.as_str()),
                Some("resource_leak" | "state_leak" | "port_leak" | "static_mutation")
            );
            if skip_schedule_analysis {
                None
            } else {
                let (_, fail_dir) = store.resolve_run(&fail_rec.run_id)?;
                Some(analyze_failure(
                    &store,
                    ctx.adapter.as_ref(),
                    &template_req,
                    fail_rec,
                    &fail_dir,
                    &batch.retained_passing,
                    Some(jobs),
                )?)
            }
        } else {
            None
        }
    } else {
        None
    };
    if effective_args.keep_passing >= 1 {
        if let Some(ref an) = analysis {
            let pass_ids: [&str; 2] = [
                an.first_divergence
                    .as_ref()
                    .map(|d| d.passing_run_id.as_str())
                    .unwrap_or(""),
                an.passing_fork_run_id.as_deref().unwrap_or(""),
            ];
            for pass_id in pass_ids {
                if pass_id.is_empty()
                    || batch.retained_passing.iter().any(|r| r.run_id == pass_id)
                {
                    continue;
                }
                if let Ok((pass_rec, _)) = store.read_run_record(pass_id) {
                    batch.retained_passing.push(pass_rec);
                }
            }
        }
    }

    let clustering = if !batch.failed_runs.is_empty() {
        let mut deciding_locs = BTreeMap::new();
        if let Some(an) = &analysis {
            if let Some(ev) = &an.deciding_event {
                if !ev.loc.is_empty() {
                    deciding_locs.insert(an.failing_run_id.clone(), ev.loc.clone());
                }
            }
        }
        Some(cluster_runs(&store, &batch.records, &deciding_locs)?)
    } else {
        None
    };

    let outcome_breakdown = OutcomeBreakdown::from_records(&batch.records);
    let distinct_schedules = count_distinct_schedules(&batch.records);
    let zero_step_runs = count_zero_step_runs(&batch.records);
    let harness_error_runs: Vec<RunRecord> = batch
        .records
        .iter()
        .filter(|r| classify_outcome(r) == OutcomeClass::HarnessError)
        .cloned()
        .collect();
    let (unmanaged_threads_observed, unmanaged_thread_names) =
        summarize_unmanaged_threads(&batch.records);

    let confidence_bound_95 = outcome_breakdown.confidence_bound_95(distinct_schedules);

    let recommended_verify_seeds = if outcome_breakdown.target_failure > 0 {
        Some(recommended_verify_seeds(
            outcome_breakdown.target_failure,
            outcome_breakdown
                .valid_runs()
                .max(outcome_breakdown.target_failure),
            0.95,
        ))
    } else {
        None
    };

    let why_no_repro = if outcome_breakdown.target_failure == 0 {
        let mut report = build_why_no_repro_from_batch(
            &store,
            &batch.records,
            &outcome_breakdown,
            &ctx.target,
            None,
        );
        let py_flag = if ctx.runtime == RuntimeKind::Python {
            infer_python_flag_from_records(&batch.records)
        } else {
            None
        };
        let py_flag_ref = py_flag
            .as_ref()
            .map(|(flag, val)| (*flag, val.as_str()));
        normalize_why_no_repro_report(
            &mut report,
            ctx.runtime,
            effective_args.store.as_deref(),
            effective_args.jobs,
            py_flag_ref,
        );
        Some(report)
    } else {
        None
    };

    if let Some(reason) = exhaustive.as_ref().and_then(ExhaustiveReport::inconclusive_reason) {
        LAST_EXHAUSTIVE_INCONCLUSIVE_REASON.with(|cell| {
            *cell.borrow_mut() = Some(reason.to_string());
        });
    }

    Ok(CheckOutcome {
        batch,
        distinct_schedules,
        zero_step_runs,
        harness_error_runs,
        outcome_breakdown,
        replayed_prior_failures,
        replayed_prior_seeds,
        provenance,
        confidence_bound_95,
        recommended_verify_seeds,
        unmanaged_threads_observed,
        unmanaged_thread_names,
        analysis,
        exhaustive,
        guided,
        clustering,
        why_no_repro,
        target: ctx.target,
    })
}

fn handle_check(args: &CheckArgs, backend: &dyn CliBackend) -> Result<i32> {
    let outcome = execute_check_with_backend(args, backend)?;
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));

    {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        write_check_output_with_store(
            &store,
            &outcome.batch,
            outcome.analysis.as_ref(),
            outcome.exhaustive.as_ref(),
            outcome.guided.as_ref(),
            outcome.clustering.as_ref(),
            outcome.why_no_repro.as_ref(),
            backend.tool_name(),
            args.json,
            &mut out,
        )?;
    }

    Ok(check_exit_code_for_outcome(
        &outcome.outcome_breakdown,
        outcome.exhaustive.as_ref(),
    ))
}

/// Exit code when `rewind check --strategy exhaustive` finishes without failures but was inconclusive.
pub const CHECK_EXIT_INCONCLUSIVE: i32 = 2;

/// Exit code for a finished `check`: `0` only when no target failed, no run was invalid, and at
/// least one valid run (`target_pass + target_failure`, pass-cache hits included) executed. A
/// check where nothing valid ran is never reported as clean.
pub fn check_exit_code(breakdown: &OutcomeBreakdown) -> i32 {
    if breakdown.target_failure == 0 && breakdown.invalid_runs() == 0 && breakdown.valid_runs() > 0
    {
        0
    } else {
        1
    }
}

/// Exit code for a finished `check`, accounting for an inconclusive exhaustive search.
pub fn check_exit_code_for_outcome(
    breakdown: &OutcomeBreakdown,
    exhaustive: Option<&ExhaustiveReport>,
) -> i32 {
    let base = check_exit_code(breakdown);
    if base != 0 {
        return base;
    }
    if exhaustive.and_then(ExhaustiveReport::inconclusive_reason).is_some() {
        return CHECK_EXIT_INCONCLUSIVE;
    }
    0
}

fn write_strategy_summaries(
    exhaustive: Option<&ExhaustiveReport>,
    guided: Option<&GuidedReport>,
    out: &mut impl Write,
    mut keep_writing: bool,
) -> Result<bool> {
    if keep_writing {
        if let Some(ex) = exhaustive {
            keep_writing = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "exhaustive (max_preemptions={}): explored={} pruned_equivalent={} pruned_bound={} exhaustive_proven={} max_runs={} budget_exhausted={}",
                    ex.max_preemptions,
                    ex.explored,
                    ex.pruned_equivalent,
                    ex.pruned_preemption_bound,
                    ex.exhaustive_proven,
                    ex.max_runs,
                    ex.budget_exhausted,
                ),
            )?;
            if keep_writing {
                if let Some(reason) = ex.inconclusive_reason() {
                    keep_writing = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("exhaustive inconclusive: {reason}"),
                    )?;
                } else if !ex.exhaustive_proven && !ex.coverage_gaps.is_empty() {
                    keep_writing = write_line_ignoring_broken_pipe(
                        out,
                        format_args!(
                            "exhaustive coverage NOT certified: {} run(s) lack a complete decision manifest (first: {})",
                            ex.coverage_gaps.len(),
                            ex.coverage_gaps[0],
                        ),
                    )?;
                }
            }
        }
    }
    if keep_writing {
        if let Some(gd) = guided {
            keep_writing = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "guided: unique_causal_edges={} (read_from={}, lock_order={}, sync_handoff={}) corpus_size={}",
                    gd.unique_edges,
                    gd.read_from_edges,
                    gd.lock_order_edges,
                    gd.sync_handoff_edges,
                    gd.corpus_size,
                ),
            )?;
        }
    }
    Ok(keep_writing)
}

fn write_clustering_summary(
    clustering: Option<&ClusterReport>,
    out: &mut impl Write,
    mut keep_writing: bool,
) -> Result<bool> {
    if keep_writing {
        if let Some(cl) = clustering {
            keep_writing = write_line_ignoring_broken_pipe(
                out,
                format_args!("clustering: {}", cl.summary),
            )?;
            if keep_writing {
                if let Some(top) = cl.ordering_predicates.first() {
                    keep_writing = write_line_ignoring_broken_pipe(
                        out,
                        format_args!(
                            "top ordering predicate: {} (score={:.2}, P(fail|order)={:.2} vs {:.2}, support={})",
                            top.predicate,
                            top.score,
                            top.p_fail_given_a_before_b,
                            top.p_fail_given_b_before_a,
                            top.support,
                        ),
                    )?;
                }
            }
        }
    }
    Ok(keep_writing)
}

#[allow(clippy::too_many_arguments)]
fn write_check_diagnostics(
    harness_error_runs: &[&RunRecord],
    records: &[RunRecord],
    breakdown: &OutcomeBreakdown,
    step_budget_note: Option<&str>,
    unmanaged_threads_observed: u64,
    unmanaged_thread_names: &[String],
    out: &mut impl Write,
    mut keep_writing: bool,
) -> Result<bool> {
    if keep_writing {
        if let Some(note) = step_budget_note {
            keep_writing = write_line_ignoring_broken_pipe(out, format_args!("{note}"))?;
        }
    }
    let harness_error_count = breakdown.harness_error;
    if keep_writing && harness_error_count > 0 {
        keep_writing = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{harness_error_count} harness errors (agent/worker failed before test ran; not a test bug)"
            ),
        )?;
        if keep_writing {
            if let Some(first_he) = harness_error_runs.first() {
                if let Some(failure) = &first_he.failure {
                    keep_writing = write_line_ignoring_broken_pipe(
                        out,
                        format_args!(
                            "harness error (seed {}, run {}) [{}]: {}",
                            first_he.seed, first_he.run_id, failure.kind, failure.message
                        ),
                    )?;
                }
            }
        }
    }
    if keep_writing && breakdown.instrumentation_abort > 0 {
        keep_writing = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{} instrumentation aborts (worker instrumentation aborted; excluded from validRuns)",
                breakdown.instrumentation_abort
            ),
        )?;
    }
    if keep_writing && breakdown.environment_failure > 0 {
        keep_writing = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{} environment failures (infra/port/timeout collision; excluded from validRuns)",
                breakdown.environment_failure
            ),
        )?;
        if keep_writing {
            if let Some(line) = first_environment_failure_line(records) {
                keep_writing = write_line_ignoring_broken_pipe(out, format_args!("{line}"))?;
            }
        }
    }
    if keep_writing && breakdown.target_not_reached > 0 {
        keep_writing = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{} target-not-reached runs (target test never executed; excluded from validRuns)",
                breakdown.target_not_reached
            ),
        )?;
    }
    if keep_writing && unmanaged_threads_observed > 0 {
        keep_writing = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "warning: unmanaged threads observed outside scheduler boundary (count={}, threads=[{}])",
                unmanaged_threads_observed,
                unmanaged_thread_names.join(", ")
            ),
        )?;
    }
    Ok(keep_writing)
}

#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn write_check_output(
    batch: &CheckBatchResult,
    analysis: Option<&AnalysisResult>,
    exhaustive: Option<&ExhaustiveReport>,
    guided: Option<&GuidedReport>,
    clustering: Option<&ClusterReport>,
    tool_name: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let store = RunStore::new(resolve_store_dir(None));
    write_check_output_with_store(
        &store,
        batch,
        analysis,
        exhaustive,
        guided,
        clustering,
        None,
        tool_name,
        json,
        out,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn write_check_output_with_store(
    store: &RunStore,
    batch: &CheckBatchResult,
    analysis: Option<&AnalysisResult>,
    exhaustive: Option<&ExhaustiveReport>,
    guided: Option<&GuidedReport>,
    clustering: Option<&ClusterReport>,
    precomputed_why_no_repro: Option<&WhyNoReproReport>,
    tool_name: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let total = batch.records.len();
    let breakdown = OutcomeBreakdown::from_records(&batch.records);
    let distinct = count_distinct_schedules(&batch.records);
    let zero_step_runs = count_zero_step_runs(&batch.records);
    let harness_error_runs: Vec<&RunRecord> = batch
        .records
        .iter()
        .filter(|r| classify_outcome(r) == OutcomeClass::HarnessError)
        .collect();
    let harness_error_count = breakdown.harness_error;
    let failed_count = breakdown.target_failure;
    let passed_count = breakdown.target_pass;
    let valid_runs = breakdown.valid_runs();
    let (unmanaged_threads_observed, unmanaged_thread_names) =
        summarize_unmanaged_threads(&batch.records);
    let confidence_bound_95 = breakdown.confidence_bound_95(distinct);
    let step_budget_note = rewind_core::schema::step_budget_exhausted_guidance(&batch.records);
    let recommended_verify_seeds_val = if failed_count > 0 {
        Some(recommended_verify_seeds(
            failed_count,
            valid_runs.max(failed_count),
            0.95,
        ))
    } else {
        None
    };

    let first_failure = batch
        .failed_runs
        .iter()
        .find(|r| classify_outcome(r) == OutcomeClass::TargetFailure);
    let why_no_repro = if breakdown.target_failure == 0 {
        Some(match precomputed_why_no_repro {
            Some(why) => why.clone(),
            None => {
                let target = batch
                    .records
                    .first()
                    .map(|r| r.target.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown");
                build_why_no_repro_from_batch(store, &batch.records, &breakdown, target, None)
            }
        })
    } else {
        None
    };
    let has_non_replayable = batch.failed_runs.iter().any(|r| !r.is_replayable())
        || batch.records.iter().any(|r| !r.is_replayable());
    let non_replayable_note = if has_non_replayable {
        " (non-replayable: unmanaged block)"
    } else {
        ""
    };

    if json {
        let mut next = Vec::new();
        if let Some(fail_rec) = first_failure {
            next.push(format!("{tool_name} replay {}", fail_rec.run_id));
            if let Some(pstep) = analysis.and_then(|an| {
                an.passing_fork_run_id
                    .as_ref()
                    .and(an.passing_fork_step)
            }) {
                let fork_cmd = if tool_name == "rewind" {
                    "replay fork"
                } else {
                    "fork"
                };
                next.push(format!("{tool_name} {fork_cmd} {} --from {pstep}", fail_rec.run_id));
            }
        } else if let Some(why) = &why_no_repro {
            next.extend(why.next_commands.iter().cloned());
        }
        let (retained_passing, retained_passing_total_raw, retained_passing_is_truncated) =
            compact_run_slice_json(&batch.retained_passing, CHECK_JSON_MAX_RUNS);
        let (failed_runs, failed_runs_total_raw, failed_runs_is_truncated) =
            compact_run_slice_json(&batch.failed_runs, CHECK_JSON_MAX_RUNS);
        let (harness_error_runs_json, harness_total_raw, harness_is_truncated) =
            compact_run_slice_json(&harness_error_runs, CHECK_JSON_MAX_RUNS);
        let payload = CheckJsonOutput {
            total_schedules: total,
            distinct_schedules: distinct,
            zero_step_runs,
            valid_runs,
            passed: passed_count,
            failed: failed_count,
            harness_errors: harness_error_count,
            outcome_breakdown: breakdown,
            confidence_bound_95,
            recommended_verify_seeds: recommended_verify_seeds_val,
            step_budget_exhausted_note: step_budget_note.clone(),
            unmanaged_threads_observed,
            first_failure: first_failure.map(compact_run_record_json),
            analysis,
            exhaustive: exhaustive.map(compact_exhaustive_json),
            inconclusive_reason: exhaustive.and_then(ExhaustiveReport::inconclusive_reason),
            guided,
            clustering,
            why_no_repro,
            retained_passing,
            retained_passing_total: retained_passing_is_truncated
                .then_some(retained_passing_total_raw),
            retained_passing_truncated: retained_passing_is_truncated.then_some(true),
            failed_runs,
            failed_runs_total: failed_runs_is_truncated.then_some(failed_runs_total_raw),
            failed_runs_truncated: failed_runs_is_truncated.then_some(true),
            harness_error_runs: harness_error_runs_json,
            harness_error_runs_total: harness_is_truncated.then_some(harness_total_raw),
            harness_error_runs_truncated: harness_is_truncated.then_some(true),
            next,
        };
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&payload)?),
        )?;
    } else if let Some(fail_rec) = first_failure {
        let mut keep_writing = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{total} schedules ({distinct} distinct): {passed_count} passed, {failed_count} failed (first failure: seed {}, run {}){non_replayable_note}",
                fail_rec.seed, fail_rec.run_id
            ),
        )?;
        if keep_writing {
            if let Some(failure) = &fail_rec.failure {
                keep_writing = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("failure [{}]: {}", failure.kind, failure.message),
                )?;
                if keep_writing {
                    if let Some(dl) = &failure.deadlock {
                        let chain: Vec<String> = dl
                            .cycle
                            .iter()
                            .map(|e| {
                                format!(
                                    "{} (holds [{}], waits_for {})",
                                    e.thread,
                                    e.holds.join(","),
                                    e.waits_for
                                )
                            })
                            .collect();
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!("deadlock cycle: {}", chain.join(" -> ")),
                        )?;
                    }
                }
            }
        }
        if keep_writing {
            if let Some(an) = analysis {
                if let Some(ds) = an.deciding_step {
                    if let Some(ev) = &an.deciding_event {
                        let loc = if ev.loc.is_empty() { "<unknown>" } else { &ev.loc };
                        let detail = if ev.detail.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", ev.detail)
                        };
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "step {} decides it: {} at {} {}{}",
                                ds, ev.tid, loc, ev.op, detail
                            ),
                        )?;
                    } else {
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!("step {ds} decides it"),
                        )?;
                    }
                } else if let Some((lo, hi)) = an.deciding_range {
                    keep_writing = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("steps {lo}..={hi} decide it"),
                    )?;
                }
                if keep_writing {
                    if let Some(div) = &an.first_divergence {
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "first divergence from passing run {} at step {}: expected [{}], actual [{}]",
                                div.passing_run_id, div.step, div.expected, div.actual
                            ),
                        )?;
                    }
                }
                if keep_writing {
                    if let (Some(pid), Some(pstep)) =
                        (&an.passing_fork_run_id, an.passing_fork_step)
                    {
                        let fork_cmd = if tool_name == "rewind" {
                            "replay fork"
                        } else {
                            "fork"
                        };
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "passing fork at step {pstep}: run {pid} ({} {fork_cmd} {} --from {pstep})",
                                tool_name, fail_rec.run_id
                            ),
                        )?;
                    }
                }
                if keep_writing {
                    if let Some(w) = &an.confidence_warning {
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!("warning: {w}"),
                        )?;
                    }
                }
            }
        }
        keep_writing = write_check_diagnostics(
            &harness_error_runs,
            &batch.records,
            &breakdown,
            step_budget_note.as_deref(),
            unmanaged_threads_observed,
            &unmanaged_thread_names,
            out,
            keep_writing,
        )?;
        keep_writing = write_clustering_summary(clustering, out, keep_writing)?;
        keep_writing = write_strategy_summaries(exhaustive, guided, out, keep_writing)?;
        if keep_writing {
            write_line_ignoring_broken_pipe(
                out,
                format_args!("replay with: {} replay {}", tool_name, fail_rec.run_id),
            )?;
        }
    } else {
        let ci_note = if failed_count == 0 && harness_error_count == 0 && distinct > 0 {
            confidence_bound_95
                .map(|ub| format!(" (95% CI: failure rate < {:.1}%)", ub * 100.0))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let mut keep_writing = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{total} schedules ({distinct} distinct): {passed_count} passed, 0 failed{ci_note}{non_replayable_note}"
            ),
        )?;
        if keep_writing
            && harness_error_count == 0
            && distinct == 0
            && zero_step_runs > 0
            && !zero_steps_explained_by_environment(&breakdown)
        {
            keep_writing = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "0 distinct schedules explored (0 scheduling steps recorded — threads may have run outside the managed boundary)"
                ),
            )?;
        }
        keep_writing = write_check_diagnostics(
            &harness_error_runs,
            &batch.records,
            &breakdown,
            step_budget_note.as_deref(),
            unmanaged_threads_observed,
            &unmanaged_thread_names,
            out,
            keep_writing,
        )?;
        if keep_writing {
            if let Some(cnf) = rewind_core::triage::batch_class_not_found_target(&batch.records) {
                keep_writing =
                    write_line_ignoring_broken_pipe(out, format_args!("hint: {}", cnf.hint()))?;
            }
        }
        keep_writing = write_strategy_summaries(exhaustive, guided, out, keep_writing)?;
        if keep_writing {
            if let Some(why) = &why_no_repro {
                for line in why.render_control_footer() {
                    if !write_line_ignoring_broken_pipe(out, format_args!("{line}"))? {
                        break;
                    }
                }
            }
        }
    }

    flush_ignoring_broken_pipe(out)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplayJsonOutput<'a> {
    identical: bool,
    parent_run_id: &'a str,
    run: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs_drift: Option<&'a InputsDrift>,
}

pub fn execute_replay_with_backend(
    args: &ReplayArgs,
    backend: &dyn CliBackend,
    store: &RunStore,
    parent: &RunRecord,
    parent_dir: PathBuf,
) -> Result<ReplayOutcome> {
    let existing = backend.resolve_for_existing_detailed(parent)?;
    let current_inputs_hash = existing
        .inputs_hash
        .unwrap_or_else(|| parent.inputs_hash.clone());
    let current_runtime_version = existing
        .runtime_version
        .unwrap_or_else(|| parent.runtime_version.clone());
    let inputs_drift = detect_inputs_drift(&parent.inputs_hash, &current_inputs_hash);
    let policy = load_recorded_launch_policy(parent, Some(&parent_dir));
    let max_steps = args.max_steps.unwrap_or(parent.max_steps);
    let timeout_virtual_ns = match &args.timeout_virtual {
        Some(dur) => parse_duration_ns(dur)?,
        None => parent.timeout_virtual_ns,
    };
    let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;
    let adapter = maybe_wrap_launch_policy_adapter(existing.adapter, &policy);

    let req = RunRequest {
        runtime: parent.runtime,
        target: parent.target.clone(),
        mode: RunMode::Replay {
            parent_run_id: parent.run_id.clone(),
            parent_dir,
        },
        strategy: StrategyKind::Replay,
        seed: parent.seed,
        depth: parent.depth,
        max_steps,
        timeout_virtual_ns,
        debug: args.debug,
        inputs_hash: current_inputs_hash,
        runtime_version: current_runtime_version,
        unmanaged_block_ms: resolve_unmanaged_block_ms(policy.unmanaged_block_ms),
        target_kind: existing.target_kind,
        preempt_on: existing.preempt_on,
        detect_external_io: parent.detect_external_io,
        fail_on_external_io: parent.fail_on_external_io,
        fault_inject: parent.fault_inject.clone(),
        granularity: args
            .granularity
            .map(|g| g.as_str().to_string())
            .unwrap_or_else(|| {
                if parent.granularity.is_empty() {
                    "full".to_string()
                } else {
                    parent.granularity.clone()
                }
            }),
        virtual_cpus: if parent.virtual_cpus == 0 {
            DEFAULT_VIRTUAL_CPUS
        } else {
            parent.virtual_cpus
        },
        timezone: if parent.timezone.is_empty() {
            DEFAULT_TIMEZONE.to_string()
        } else {
            parent.timezone.clone()
        },
        locale: if parent.locale.is_empty() {
            DEFAULT_LOCALE.to_string()
        } else {
            parent.locale.clone()
        },
        perturbations: {
            let mut p = parent.perturbations.clone();
            if p.clock_epoch_ms.is_none() {
                p.clock_epoch_ms = policy.clock_epoch_ms;
            }
            p
        },
        pct_horizon: policy.pct_horizon,
        conflict_sites: policy.conflict_sites,
        first_concurrent_step: policy.first_concurrent_step,
        last_concurrent_step: policy.last_concurrent_step,
        pass_fast: false,
        no_cache: false,
        wall_timeout_ms,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: policy.port_isolation,
        port_range_base: policy.port_range_base,
        port_range_size: policy.port_range_size,
        netns: policy.netns,
        snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
        no_warm_pool: policy.no_warm_pool,
    };

    let rec = execute_single_run(store, adapter.as_ref(), &req)?;

    let identical = replay_is_identical(&rec, parent);

    let parent_failure_step = parent
        .failure
        .as_ref()
        .and_then(|f| f.step.or_else(|| f.divergence.as_ref().map(|d| d.step)));

    Ok(ReplayOutcome {
        parent_run_id: parent.run_id.clone(),
        parent_failure_step,
        parent_replayable: parent.replayable,
        run: rec,
        identical,
        store_dir: store.root().to_path_buf(),
        inputs_drift,
    })
}

/// Strict replay equivalence + evidence-eligibility check delegating to
/// [`rewind_core::evidence::is_replay_equivalent`].
pub fn replay_is_identical(rec: &RunRecord, parent: &RunRecord) -> bool {
    rewind_core::evidence::is_replay_equivalent(parent, rec)
}

fn handle_replay(args: &ReplayArgs, backend: &dyn CliBackend) -> Result<i32> {
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let (parent, parent_dir) = store.read_run_record(&args.run_id)?;

    let outcome = execute_replay_with_backend(args, backend, &store, &parent, parent_dir)?;
    let rec = &outcome.run;
    let identical = outcome.identical;

    {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        write_replay_output(
            &outcome.parent_run_id,
            outcome.parent_replayable,
            rec,
            identical,
            outcome.inputs_drift.as_ref(),
            args.json,
            &mut out,
        )?;
    }
    if !args.json && !identical && rec.status != RunStatus::Divergence {
        if let Some(failure) = &rec.failure {
            let non_replayable_note =
                if !rec.is_replayable() || outcome.parent_replayable == Some(false) {
                    " (non-replayable: unmanaged block)"
                } else {
                    ""
                };
            eprintln!(
                "replay error (run {}): {}{non_replayable_note}",
                rec.run_id, failure.message
            );
        }
    }

    if identical {
        Ok(0)
    } else if rec.status == RunStatus::Divergence {
        Ok(2)
    } else {
        Ok(1)
    }
}

fn write_replay_output(
    parent_run_id: &str,
    parent_replayable: Option<bool>,
    rec: &RunRecord,
    identical: bool,
    inputs_drift: Option<&InputsDrift>,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let non_replayable_note = if !rec.is_replayable() || parent_replayable == Some(false) {
        " (non-replayable: unmanaged block)"
    } else {
        ""
    };
    if json {
        let payload = ReplayJsonOutput {
            identical,
            parent_run_id,
            run: compact_run_record_json(rec),
            inputs_drift,
        };
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&payload)?),
        )?;
    } else {
        let keep = if identical {
            write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "identical: {} events over {} steps (run {}, {}){non_replayable_note}",
                    rec.event_count, rec.steps, rec.run_id, rec.event_hash
                ),
            )?
        } else if rec.status == RunStatus::Divergence {
            if let Some(div) = rec.failure.as_ref().and_then(|f| f.divergence.as_ref()) {
                write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "divergence at step {} (run {}): expected [{}], actual [{}]{non_replayable_note}",
                        div.step, rec.run_id, div.expected, div.actual
                    ),
                )?
            } else {
                write_line_ignoring_broken_pipe(
                    out,
                    format_args!("divergence detected (run {}){non_replayable_note}", rec.run_id),
                )?
            }
        } else if !non_replayable_note.is_empty() {
            write_line_ignoring_broken_pipe(
                out,
                format_args!("replay status {} (run {}){non_replayable_note}", rec.status, rec.run_id),
            )?
        } else {
            true
        };
        if keep {
            if let Some(drift) = inputs_drift {
                write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "warning: inputsDrift: parent={} current={}",
                        drift.parent_inputs_hash, drift.current_inputs_hash
                    ),
                )?;
            }
        }
    }

    flush_ignoring_broken_pipe(out)
}

/// Compute CLI exit code for `fork`:
/// - `2` for `RunStatus::Divergence`
/// - `0` ONLY for `OutcomeClass::TargetPass`
/// - `1` for failures, `TargetNotReached`, instrumentation aborts, environment/harness errors, or step budget exhaustion.
pub fn fork_exit_code(rec: &RunRecord) -> i32 {
    if rec.status == RunStatus::Divergence {
        2
    } else if classify_outcome(rec) == OutcomeClass::TargetPass {
        0
    } else {
        1
    }
}

pub fn execute_fork_with_backend(
    args: &ForkArgs,
    backend: &dyn CliBackend,
    store: &RunStore,
    parent: &RunRecord,
    parent_dir: PathBuf,
    from_step: u64,
) -> Result<ForkOutcome> {
    let total_steps = resolve_fork_parent_steps(Some(parent), &parent_dir).unwrap_or(parent.steps);
    validate_fork_from_step(&parent.run_id, from_step, total_steps)?;
    if let Some(strategy) = args.strategy {
        crate::cli::validate_cli_strategy(strategy, None)?;
    }
    let existing = backend.resolve_for_existing_detailed(parent)?;
    let current_inputs_hash = existing
        .inputs_hash
        .unwrap_or_else(|| parent.inputs_hash.clone());
    let current_runtime_version = existing
        .runtime_version
        .unwrap_or_else(|| parent.runtime_version.clone());
    let inputs_drift = detect_inputs_drift(&parent.inputs_hash, &current_inputs_hash);
    let policy = load_recorded_launch_policy(parent, Some(&parent_dir));

    let strategy: StrategyKind = args
        .strategy
        .map(Into::into)
        .unwrap_or(match parent.strategy {
            StrategyKind::Pct
            | StrategyKind::Random
            | StrategyKind::Wakeup
            | StrategyKind::PctSync
            | StrategyKind::Conflict
            | StrategyKind::Starve
            | StrategyKind::Exhaustive
            | StrategyKind::Guided => parent.strategy,
            _ => StrategyKind::Pct,
        });
    let seed = args.seed.unwrap_or_else(|| parent.seed.wrapping_add(1));
    let depth = args.depth.unwrap_or(parent.depth);
    let max_steps = args.max_steps.unwrap_or(parent.max_steps);
    let timeout_virtual_ns = match &args.timeout_virtual {
        Some(dur) => parse_duration_ns(dur)?,
        None => parent.timeout_virtual_ns,
    };
    let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;
    let adapter = maybe_wrap_launch_policy_adapter(existing.adapter, &policy);

    let req = RunRequest {
        runtime: parent.runtime,
        target: parent.target.clone(),
        mode: RunMode::Fork {
            parent_run_id: parent.run_id.clone(),
            parent_dir,
            from_step,
        },
        strategy,
        seed,
        depth,
        max_steps,
        timeout_virtual_ns,
        debug: args.debug,
        inputs_hash: current_inputs_hash,
        runtime_version: current_runtime_version,
        unmanaged_block_ms: resolve_unmanaged_block_ms(policy.unmanaged_block_ms),
        target_kind: existing.target_kind,
        preempt_on: existing.preempt_on,
        detect_external_io: parent.detect_external_io,
        fail_on_external_io: parent.fail_on_external_io,
        fault_inject: parent.fault_inject.clone(),
        granularity: args
            .granularity
            .map(|g| g.as_str().to_string())
            .unwrap_or_else(|| {
                if parent.granularity.is_empty() {
                    "full".to_string()
                } else {
                    parent.granularity.clone()
                }
            }),
        virtual_cpus: if parent.virtual_cpus == 0 {
            DEFAULT_VIRTUAL_CPUS
        } else {
            parent.virtual_cpus
        },
        timezone: if parent.timezone.is_empty() {
            DEFAULT_TIMEZONE.to_string()
        } else {
            parent.timezone.clone()
        },
        locale: if parent.locale.is_empty() {
            DEFAULT_LOCALE.to_string()
        } else {
            parent.locale.clone()
        },
        perturbations: {
            let mut p = parent.perturbations.clone();
            if p.clock_epoch_ms.is_none() {
                p.clock_epoch_ms = policy.clock_epoch_ms;
            }
            p
        },
        pct_horizon: policy.pct_horizon,
        conflict_sites: policy.conflict_sites,
        first_concurrent_step: policy.first_concurrent_step,
        last_concurrent_step: policy.last_concurrent_step,
        pass_fast: false,
        no_cache: false,
        wall_timeout_ms,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: policy.port_isolation,
        port_range_base: policy.port_range_base,
        port_range_size: policy.port_range_size,
        netns: policy.netns,
        snapshot: args.snapshot.to_run_config(),
        no_warm_pool: policy.no_warm_pool,
    };

    let rec = execute_single_run(store, adapter.as_ref(), &req)?;

    Ok(ForkOutcome {
        parent_run_id: parent.run_id.clone(),
        from_step,
        run: rec,
        store_dir: store.root().to_path_buf(),
        inputs_drift,
    })
}

fn handle_fork(args: &ForkArgs, backend: &dyn CliBackend) -> Result<i32> {
    let from_step = args.resolve_from_step()?;
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let (parent, parent_dir) = store.read_run_record(&args.run_id)?;
    let outcome = execute_fork_with_backend(args, backend, &store, &parent, parent_dir, from_step)?;

    {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        write_fork_output(
            &outcome.parent_run_id,
            from_step,
            &outcome.run,
            outcome.inputs_drift.as_ref(),
            args.json,
            &mut out,
        )?;
    }

    Ok(fork_exit_code(&outcome.run))
}

fn write_fork_output(
    parent_run_id: &str,
    from_step: u64,
    rec: &RunRecord,
    inputs_drift: Option<&InputsDrift>,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json {
        let mut val = compact_run_record_json(rec);
        if let Some(drift) = inputs_drift {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("inputsDrift".to_string(), serde_json::to_value(drift)?);
            }
        }
        let rendered = serde_json::to_string_pretty(&val)?;
        write_line_ignoring_broken_pipe(out, format_args!("{rendered}"))?;
    } else {
        let mut keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "fork {} from {}@{}: status={} seed={} steps={} events={}",
                rec.run_id, parent_run_id, from_step, rec.status, rec.seed, rec.steps, rec.event_count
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
        if keep {
            if let Some(drift) = inputs_drift {
                write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "warning: inputsDrift: parent={} current={}",
                        drift.parent_inputs_hash, drift.current_inputs_hash
                    ),
                )?;
            }
        }
    }

    flush_ignoring_broken_pipe(out)
}

pub fn execute_fork_sweep_with_backend(
    args: &ForkSweepArgs,
    backend: &dyn CliBackend,
    store: &RunStore,
    parent: &RunRecord,
    parent_dir: PathBuf,
) -> Result<ForkSweepOutcome> {
    crate::cli::validate_cli_strategy(args.strategy, None)?;
    let existing = backend.resolve_for_existing_detailed(parent)?;
    let policy = load_recorded_launch_policy(parent, Some(&parent_dir));
    let current_inputs_hash = existing
        .inputs_hash
        .unwrap_or_else(|| parent.inputs_hash.clone());
    if let Some(drift) = detect_inputs_drift(&parent.inputs_hash, &current_inputs_hash) {
        eprintln!(
            "warning: inputsDrift detected on fork-sweep of {} (parent={} current={})",
            parent.run_id, drift.parent_inputs_hash, drift.current_inputs_hash
        );
    }
    let timeout_virtual_ns = match &args.timeout_virtual {
        Some(dur) => Some(parse_duration_ns(dur)?),
        None => None,
    };
    let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;
    let granularity = args
        .granularity
        .map(|g| g.as_str().to_string())
        .unwrap_or_else(|| {
            if parent.granularity.is_empty() {
                "full".to_string()
            } else {
                parent.granularity.clone()
            }
        });

    let cfg = ForkSweepConfig {
        from_step: args.from,
        to_step: args.to,
        stride: args.stride,
        seeds_per_step: args.seeds,
        base_seed: args.seed,
        strategy: args.strategy.into(),
        stop_on_fail: !args.keep_going,
        keep_passing: args.keep_passing,
        jobs: args.jobs,
        target_kind: existing.target_kind,
        preempt_on: existing.preempt_on,
        granularity,
        max_steps: args.max_steps.unwrap_or(parent.max_steps),
        depth: args.depth,
        timeout_virtual_ns,
        debug: args.debug,
        unmanaged_block_ms: resolve_unmanaged_block_ms(policy.unmanaged_block_ms),
        wall_timeout_ms,
        snapshot: args.snapshot.to_run_config(),
        no_warm_pool: args.no_warm_pool || policy.no_warm_pool,
    };

    let adapter = maybe_wrap_launch_policy_adapter(existing.adapter, &policy);
    let result = execute_fork_sweep(store, adapter.as_ref(), parent, &parent_dir, &cfg)?;
    Ok(ForkSweepOutcome {
        result,
        store_dir: store.root().to_path_buf(),
    })
}

fn handle_fork_sweep(args: &ForkSweepArgs, backend: &dyn CliBackend) -> Result<i32> {
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let (parent, parent_dir) = store.read_run_record(&args.run_id)?;
    let outcome = execute_fork_sweep_with_backend(args, backend, &store, &parent, parent_dir)?;
    let res = &outcome.result;

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if args.json {
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(res)?),
        )?;
    } else {
        let mut keep = write_line_ignoring_broken_pipe(
            &mut out,
            format_args!(
                "fork-sweep {} [{}..={} stride={}]: {} executed, {} passed, {} failed",
                res.parent_run_id,
                res.from_step,
                res.to_step,
                res.stride,
                res.total_executed,
                res.passed,
                res.failed_runs.len()
            ),
        )?;
        if keep && res.outcome_breakdown.invalid_runs() > 0 {
            let bd = &res.outcome_breakdown;
            let mut notes = Vec::new();
            if bd.harness_error > 0 {
                notes.push(format!("harness_errors={}", bd.harness_error));
            }
            if bd.instrumentation_abort > 0 {
                notes.push(format!("instrumentation_aborts={}", bd.instrumentation_abort));
            }
            if bd.environment_failure > 0 {
                notes.push(format!("environment_failures={}", bd.environment_failure));
            }
            if bd.target_not_reached > 0 {
                notes.push(format!("target_not_reached={}", bd.target_not_reached));
            }
            if bd.step_budget_exhausted > 0 {
                notes.push(format!("step_budget_exhausted={}", bd.step_budget_exhausted));
            }
            if !notes.is_empty() {
                keep = write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!("non-valid outcomes: {}", notes.join(", ")),
                )?;
            }
        }
        if keep {
            if let Some(fail) = &res.first_failure {
                let msg = fail
                    .failure
                    .as_ref()
                    .map(|f| format!("{} [{}]: {}", fail.run_id, f.kind, f.message))
                    .unwrap_or_else(|| fail.run_id.clone());
                let _ = write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!(
                        "first failure at step {} seed={}: {}",
                        fail.fork_from_step.unwrap_or(0),
                        fail.seed,
                        msg
                    ),
                )?;
            }
        }
    }
    flush_ignoring_broken_pipe(&mut out)?;

    Ok(
        if res.failed_runs.is_empty() && res.outcome_breakdown.invalid_runs() == 0 {
            0
        } else {
            1
        },
    )
}

pub fn write_line_ignoring_broken_pipe(
    out: &mut impl Write,
    args: std::fmt::Arguments<'_>,
) -> Result<bool> {
    match writeln!(out, "{args}") {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub fn flush_ignoring_broken_pipe(out: &mut impl Write) -> Result<()> {
    match out.flush() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn write_events_output(
    events: &[CanonicalEvent],
    total_events: Option<usize>,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json {
        let rendered = if let Some(total) = total_events {
            let payload = serde_json::json!({
                "events": events,
                "totalEvents": total,
                "truncated": true,
            });
            serde_json::to_string_pretty(&payload)?
        } else {
            serde_json::to_string_pretty(events)?
        };
        write_line_ignoring_broken_pipe(out, format_args!("{rendered}"))?;
    } else {
        let mut keep = true;
        for ev in events {
            if !write_line_ignoring_broken_pipe(
                out,
                format_args!("{:>6} t={:<10} {}", ev.step, ev.t, format_event_summary(ev)),
            )? {
                keep = false;
                break;
            }
        }
        if keep {
            if let Some(total) = total_events {
                write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "... ({} of {} events shown; raise --limit or narrow --from/--to)",
                        events.len(),
                        total
                    ),
                )?;
            }
        }
    }
    flush_ignoring_broken_pipe(out)
}

fn write_ls_output(
    runs: &[RunRecord],
    store_root: &Path,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json {
        let compact: Vec<serde_json::Value> = runs.iter().map(compact_run_record_json).collect();
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&compact)?),
        )?;
    } else if runs.is_empty() {
        write_line_ignoring_broken_pipe(
            out,
            format_args!("no runs in {}", store_root.display()),
        )?;
    } else {
        let id_w = runs.iter().map(|r| r.run_id.len()).max().unwrap_or(12).max(12);
        if write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{:<id_w$} {:<15} {:<8} {:<10} {:<8} {}",
                "RUN_ID", "STATUS", "STRAT", "SEED", "STEPS", "TARGET"
            ),
        )? {
            for r in runs {
                if !write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "{:<id_w$} {:<15} {:<8} {:<10} {:<8} {}",
                        r.run_id,
                        r.status.to_string(),
                        r.strategy.to_string(),
                        r.seed,
                        r.steps,
                        r.target
                    ),
                )? {
                    break;
                }
            }
        }
    }
    flush_ignoring_broken_pipe(out)
}

fn handle_events(args: &EventsArgs) -> Result<i32> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    handle_events_to(args, &mut out)
}

fn handle_events_to(args: &EventsArgs, out: &mut impl Write) -> Result<i32> {
    if let (Some(from), Some(to)) = (args.from, args.to) {
        if from > to {
            anyhow::bail!("invalid step range: --from ({from}) must be <= --to ({to})");
        }
    }
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let (_rec, run_dir) = store.read_run_record(&args.run_id)?;

    let kind_filter = match &args.kind {
        Some(k) => match EventKind::from_str_name(k) {
            Some(parsed) => Some(parsed),
            None => anyhow::bail!("unknown event kind '{k}'"),
        },
        None => None,
    };

    let events_path = run_dir.join("events.jsonl");
    if !events_path.is_file() && _rec.status == RunStatus::Pass {
        anyhow::bail!(
            "run {} has no events.jsonl (passing runs keep no events by default; re-run with --keep-passing)",
            _rec.run_id
        );
    }

    let keep = |ev: &CanonicalEvent| {
        args.from.map_or(true, |from| ev.step >= from)
            && args.to.map_or(true, |to| ev.step <= to)
            && args.thread.as_ref().map_or(true, |tid| &ev.tid == tid)
            && kind_filter.map_or(true, |kind| ev.kind == kind)
    };
    // Stream the log (same validation and errors as `read_run_events`), retaining only matches.
    let mut filtered: Vec<CanonicalEvent> = Vec::new();
    rewind_core::events::for_each_validated_event(&events_path, |ev| {
        if keep(&ev) {
            filtered.push(ev);
        }
    })?;

    let total_events = apply_events_limit(&mut filtered, args.limit);
    write_events_output(&filtered, total_events, args.json, out)?;

    Ok(0)
}

fn handle_ls(args: &LsArgs) -> Result<i32> {
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let status_filter = match &args.status {
        Some(s) => match RunStatus::from_str_name(s) {
            Some(parsed) => Some(parsed),
            None => anyhow::bail!("unknown status '{s}'"),
        },
        None => None,
    };

    let runs = store.list_runs(status_filter, args.target.as_deref(), args.limit)?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_ls_output(&runs, store.root(), args.json, &mut out)?;

    Ok(0)
}

fn write_audit_bytecode_output(
    report: &rewind_core::classfile::BytecodeAuditReport,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let gradle_findings = report
        .gradle_report
        .as_ref()
        .map_or(0, |g| g.findings.len());
    let next_cmds: Vec<String> = if !report.concurrency_findings.is_empty() || gradle_findings > 0 {
        vec![
            "rewind inspect slice --classpath <CLASSES> --stack-trace-file <TRACE> --output-bci-set target-bci.json"
                .to_string(),
        ]
    } else {
        vec!["rewind check --all-deterministic --seeds 50 -- <TEST_CLASS>".to_string()]
    };
    if json {
        let mut val = serde_json::to_value(report)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("next".to_string(), serde_json::json!(next_cmds));
        }
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        let mut keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "audit-bytecode: classes_scanned={} summary_methods={} effectively_final_fields={} concurrency_findings={} gradle_findings={} sha256={}",
                report.classes_scanned,
                report.summary_methods,
                report.effectively_final_fields,
                report.concurrency_findings.len(),
                gradle_findings,
                report.classpath_sha256,
            ),
        )?;
        if keep {
            if let Some(ref path) = report.summary_written_to {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("summary written to: {path}"),
                )?;
            }
        }
        for note in &report.analysis_notes {
            if !keep {
                break;
            }
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("incomplete: analysis note: {note}"),
            )?;
        }
        if keep && !report.parse_failures.is_empty() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "incomplete: {} class file(s) could not be parsed and were not analysed:",
                    report.parse_failures.len()
                ),
            )?;
            for pf in &report.parse_failures {
                if !keep {
                    break;
                }
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("  parse failure: {}: {}", pf.origin, pf.reason),
                )?;
            }
        }
        for f in &report.concurrency_findings {
            if !keep {
                break;
            }
            let loc = match (&f.source_file, f.line) {
                (Some(sf), Some(ln)) => format!("{sf}:{ln}"),
                (Some(sf), None) => sf.clone(),
                _ => format!("bci:{}", f.bci),
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  [concurrency/{:?}/{:?}] {}.{} ({loc}, {}) - {}",
                    f.kind, f.severity, f.class_name, f.method_name, f.field_or_lock, f.description
                ),
            )?;
            if keep && !f.remediation.is_empty() {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("    remediation: {}", f.remediation),
                )?;
            }
        }
        if let Some(ref gradle_rep) = report.gradle_report {
            for f in &gradle_rep.findings {
                if !keep {
                    break;
                }
                let loc = match (&f.source_file, f.line) {
                    (Some(sf), Some(ln)) => format!("{sf}:{ln}"),
                    (Some(sf), None) => sf.clone(),
                    _ => format!("bci:{}", f.bci),
                };
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "  [gradle/{:?}/{:?}] {}.{} ({loc}, {}) - {}",
                        f.kind,
                        f.severity,
                        f.class_name,
                        f.method_name,
                        f.target_api_or_property,
                        f.description
                    ),
                )?;
                if keep && !f.remediation.is_empty() {
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("    remediation: {}", f.remediation),
                    )?;
                }
            }
        }
        if keep && (!report.concurrency_findings.is_empty() || gradle_findings > 0) {
            let _ = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "next: rewind inspect slice --classpath <CLASSES> --stack-trace-file <TRACE> --output-bci-set target-bci.json"
                ),
            )?;
        }
    }
    flush_ignoring_broken_pipe(out)
}

pub fn handle_audit_bytecode(args: &AuditBytecodeArgs) -> Result<i32> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for cp in &args.classpath {
        if seen.insert(cp.clone()) {
            roots.push(cp.clone());
        }
    }
    let discover_dir = match args.project_dir {
        Some(ref project_dir) => Some(project_dir.clone()),
        None if args.classpath.is_empty() && args.gradle => Some(std::env::current_dir()?),
        None => None,
    };
    if let Some(ref project_dir) = discover_dir {
        let discovered =
            rewind_core::classfile::gradle_static::discover_gradle_bytecode_roots(project_dir);
        if discovered.is_empty() {
            anyhow::bail!(
                "no compiled class roots found under '{}' (looked for build/classes, buildSrc, build-logic); build the project first (e.g. `./gradlew classes testClasses`) or pass --classpath <PATH>",
                project_dir.display()
            );
        }
        for r in discovered {
            if seen.insert(r.clone()) {
                roots.push(r);
            }
        }
    }

    if roots.is_empty() {
        anyhow::bail!(
            "no bytecode classpath roots found; pass --classpath <PATH> or --project-dir <DIR>"
        );
    }

    let report = rewind_core::classfile::audit_classpath(
        &roots,
        args.gradle,
        args.java_release,
        args.write_summary.as_deref(),
    )?;

    {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        write_audit_bytecode_output(&report, args.json, &mut out)?;
    }

    let total_findings = report.concurrency_findings.len()
        + report
            .gradle_report
            .as_ref()
            .map_or(0, |g| g.findings.len());
    Ok(audit_bytecode_exit_code(total_findings, report.incomplete))
}

/// Exit code reported when `audit-bytecode` found nothing but could not parse every class.
pub const AUDIT_BYTECODE_EXIT_INCOMPLETE: i32 = 3;

/// `1` on findings (even if incomplete), `3` when finding-free but some class files could
/// not be parsed, `0` only when every class file was analysed and nothing was found.
fn audit_bytecode_exit_code(total_findings: usize, incomplete: bool) -> i32 {
    if total_findings > 0 {
        1
    } else if incomplete {
        AUDIT_BYTECODE_EXIT_INCOMPLETE
    } else {
        0
    }
}

fn write_slice_crash_output(
    result: &rewind_core::classfile::slicer::SliceResult,
    output_bci_set: Option<&Path>,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json {
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(result)?),
        )?;
    } else {
        let conflict_sites = result.target_bci_set.to_conflict_sites();
        let mut keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "slice-crash: {} (resolved_frames={}, breakpoints={}, causal_shared_reads={}, causal_mutators={})",
                result.summary,
                result.resolved_frames.len(),
                result.target_bci_set.breakpoints.len(),
                result.target_bci_set.causal_shared_reads.len(),
                result.target_bci_set.causal_mutators.len(),
            ),
        )?;
        if keep && !result.target_bci_set.causal_shared_reads.is_empty() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  causal shared reads: {}",
                    result.target_bci_set.causal_shared_reads.join(", ")
                ),
            )?;
        }
        if keep && !result.target_bci_set.causal_mutators.is_empty() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  causal mutators: {}",
                    result.target_bci_set.causal_mutators.join(", ")
                ),
            )?;
        }
        if keep && !conflict_sites.is_empty() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("  surgical conflict sites: {}", conflict_sites.join(", ")),
            )?;
        }
        for bp in &result.target_bci_set.breakpoints {
            if !keep {
                break;
            }
            keep = write_line_ignoring_broken_pipe(out, format_args!("  breakpoint: {bp:?}"))?;
        }
        if keep {
            if let Some(path) = output_bci_set {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("wrote target-bci-set: {}", path.display()),
                )?;
            }
        }
        if keep && result.target_bci_set.breakpoints.is_empty() {
            let _ = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "no surgical breakpoints derived from the resolved frames; nothing to arm (no target-bci-set written)"
                ),
            )?;
        } else if keep {
            let bci_arg = output_bci_set
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<TARGET_BCI_JSON>".to_string());
            let _ = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "next: rewind check --strategy surgical --target-bci-set {bci_arg} -- <TARGET>"
                ),
            )?;
        }
    }
    flush_ignoring_broken_pipe(out)
}

pub fn handle_slice_crash(args: &SliceCrashArgs) -> Result<i32> {
    let trace = match (&args.stack_trace_file, &args.stack_trace) {
        (Some(path), _) => std::fs::read_to_string(path).map_err(|err| {
            anyhow::anyhow!("failed to read stack trace file '{}': {err}", path.display())
        })?,
        (None, Some(text)) => text.clone(),
        (None, None) => {
            anyhow::bail!(
                "slice-crash requires --stack-trace-file <PATH> or --stack-trace <TEXT>"
            );
        }
    };
    if trace.trim().is_empty() {
        anyhow::bail!("stack trace input is empty");
    }
    if args.classpath.is_empty() {
        anyhow::bail!("slice-crash requires at least one --classpath <PATH>");
    }
    rewind_core::classfile::zip_scan::validate_classpath_entries(&args.classpath)?;

    let scan = rewind_core::classfile::zip_scan::scan_classpath(&args.classpath)?;
    let mut views = Vec::with_capacity(scan.classes.len());
    let mut parse_failures = scan.invalid_classes.len();
    for lc in &scan.classes {
        match rewind_core::classfile::parser::parse_class(&lc.bytes) {
            Ok(view) => views.push(view),
            Err(_) => parse_failures += 1,
        }
    }
    if views.is_empty() {
        anyhow::bail!(
            "no classes could be read from --classpath {} ({parse_failures} class file(s) failed to parse); nothing to slice against",
            args.classpath
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let result = rewind_core::classfile::slicer::slice_crash_trace(&trace, &views)?;

    if result.resolved_frames.is_empty() {
        let frames = &result.parsed_trace.frames;
        if frames.is_empty() {
            anyhow::bail!(
                "no stack frames (`at Class.method(File.java:N)` lines) found in the stack trace; no target-bci-set written"
            );
        }
        anyhow::bail!(
            "none of the {} stack frame(s) could be found in the given --classpath ({} classes read): {}; pass the class directories/JARs that contain them. No target-bci-set written",
            frames.len(),
            views.len(),
            frames
                .iter()
                .map(|f| match f.line_number {
                    Some(line) => format!("{}.{}:{line}", f.class_name, f.method_name),
                    None => format!("{}.{}", f.class_name, f.method_name),
                })
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let has_breakpoints = !result.target_bci_set.breakpoints.is_empty();
    let written = match args.output_bci_set {
        Some(ref out_path) if has_breakpoints => {
            if let Some(parent) = out_path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            let bci_json = serde_json::to_string_pretty(&result.target_bci_set)?;
            std::fs::write(out_path, bci_json)?;
            Some(out_path.as_path())
        }
        _ => None,
    };

    {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        write_slice_crash_output(&result, written, args.json, &mut out)?;
    }

    Ok(if has_breakpoints { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::SnapshotCliArgs;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static NEXT_ID: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let seq = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir();
            std::fs::create_dir_all(&root).unwrap();
            let p = root.join(format!(
                "rewind_cli_common_test_{}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                seq
            ));
            std::fs::create_dir(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn check_exit_code_seeds_zero_valid_runs_is_never_clean() {
        // Nothing ran at all (e.g. a zero-seed request that slipped past parsing).
        assert_eq!(check_exit_code(&OutcomeBreakdown::default()), 1);
        // Only invalid runs: still non-zero, as before.
        let only_not_reached = OutcomeBreakdown {
            target_not_reached: 2,
            ..OutcomeBreakdown::default()
        };
        assert_eq!(check_exit_code(&only_not_reached), 1);
        // A failure stays non-zero.
        let failed = OutcomeBreakdown {
            target_pass: 3,
            target_failure: 1,
            ..OutcomeBreakdown::default()
        };
        assert_eq!(check_exit_code(&failed), 1);
        // At least one valid pass (fresh or pass-cache hit) with nothing else is clean.
        let one_pass = OutcomeBreakdown {
            target_pass: 1,
            ..OutcomeBreakdown::default()
        };
        assert_eq!(check_exit_code(&one_pass), 0);
    }

    struct EchoConfigAdapter;

    impl WorkerAdapter for EchoConfigAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<rewind_core::runner::WorkerCommand> {
            let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cp "$cfg" "$run_dir/captured_config.json"
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":0,"tid":"T0","kind":"EXTERNAL_IO","op":"socket.connect","loc":"app.py:5","res":"example.com:80","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
"#;
            Ok(rewind_core::runner::WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script.to_string()],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn resolve_jobs_uses_explicit_or_available_parallelism() {
        let expected_default = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        assert_eq!(resolve_jobs(None), expected_default);
        assert_eq!(resolve_jobs(Some(0)), expected_default);
        assert_eq!(resolve_jobs(Some(1)), 1);
        assert_eq!(resolve_jobs(Some(6)), 6);
    }

    #[test]
    fn check_replay_and_fork_inherit_external_io_and_fault_inject_settings() {
        use crate::cli::{CliClockEpoch, CliGranularity, CliStrategy, PerturbationArgs};
        use rewind_core::schema::ClockEpoch;

        struct MockBackend;

        impl CliBackend for MockBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Python,
                    runtime_version: "3.12.0".to_string(),
                    target: "tests/test_net.py::test_fetch".to_string(),
                    target_kind: "pytest".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:test".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.perturbations.to_config(),
                    adapter: Box::new(EchoConfigAdapter),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(EchoConfigAdapter),
                    "pytest".to_string(),
                    "line".to_string(),
                ))
            }
        }

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        let backend = MockBackend;

        let check_args = CheckArgs {
            seeds: 1,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_preemptions: 2,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Sync,
            keep_passing: 1,
            jobs: Some(1),
            debug: false,
            store: Some(store_path.clone()),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: false,
            replay_failures_first: None,
            detect_external_io: true,
            fail_on_external_io: true,
            fault_inject: vec!["net-error".to_string(), "proc-latency".to_string()],
            all_deterministic: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            no_warm_pool: false,
            perturbations: PerturbationArgs {
                clock_chaos: true,
                clock_epoch: Some(CliClockEpoch::Midnight),
                listdir_shuffle: true,
                hermetic_fs: true,
                fail_on_unhermetic_fs: true,
                scrub_env: false,
                gc_chaos: true,
                test_order_seed: Some(77),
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
                step_cost_ns: None,
                sleep_jitter_pct: None,
                fail_on_unmanaged: false,
                unmanaged: None,
                executor_descriptors: None,
                queue_delay_max_ms: None,
                fault_spec: Vec::new(),
                target_bci_set: None,
                ..PerturbationArgs::default()
            },
            target: vec!["tests/test_net.py::test_fetch".to_string()],
        };
        assert_eq!(handle_check(&check_args, &backend).unwrap(), 0);

        let store = RunStore::new(store_path.clone());
        let runs = store.list_runs(None, None, 10).unwrap();
        assert_eq!(runs.len(), 1);
        let parent = &runs[0];
        assert!(parent.detect_external_io);
        assert!(parent.fail_on_external_io);
        assert_eq!(
            parent.fault_inject,
            vec!["net-error".to_string(), "proc-latency".to_string()]
        );
        let expected_perturbations = PerturbationConfig {
            clock_chaos: true,
            clock_epoch: Some(ClockEpoch::Midnight),
            listdir_shuffle: true,
            hermetic_fs: true,
            fail_on_unhermetic_fs: true,
            scrub_env: false,
            gc_chaos: true,
            test_order_seed: Some(77),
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
            step_cost_ns: None,
            sleep_jitter_pct: None,
            fail_on_unmanaged: false,
            unmanaged_policy: None,
            executor_descriptors: None,
            queue_delay_max_ms: None,
            fault_specs: Vec::new(),
            target_kind: Some("pytest".to_string()),
            preempt_on: Some("line".to_string()),
            ..PerturbationConfig::default()
        };
        assert_eq!(parent.perturbations, expected_perturbations);

        let (_, parent_dir) = store.resolve_run(&parent.run_id).unwrap();
        let captured_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(parent_dir.join("captured_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(captured_cfg["detectExternalIo"], true);
        assert_eq!(captured_cfg["failOnExternalIo"], true);
        assert_eq!(captured_cfg["virtualCpus"], 4);
        assert_eq!(captured_cfg["timezone"], "UTC");
        assert_eq!(captured_cfg["locale"], "ROOT");
        assert_eq!(
            captured_cfg["faultInject"],
            serde_json::json!(["net-error", "proc-latency"])
        );
        assert_eq!(captured_cfg["granularity"], "sync");
        assert_eq!(captured_cfg["clockChaos"], true);
        assert_eq!(captured_cfg["clockEpoch"], "midnight");
        assert_eq!(captured_cfg["clockEpochPreset"], "midnight");
        assert_eq!(captured_cfg["listdirShuffle"], true);
        assert_eq!(captured_cfg["hermeticFs"], true);
        assert_eq!(captured_cfg["failOnUnhermeticFs"], true);
        assert_eq!(captured_cfg["scrubEnv"], false);
        assert_eq!(captured_cfg["gcChaos"], true);
        assert_eq!(captured_cfg["testOrderSeed"], 77);
        assert_eq!(captured_cfg["checkStateLeak"], true);
        assert_eq!(captured_cfg["detectSubprocess"], true);
        assert_eq!(captured_cfg["detectLockCycles"], true);
        assert_eq!(captured_cfg["detectRaces"], true);
        assert_eq!(captured_cfg["checkResourceLeaks"], true);
        assert_eq!(captured_cfg["cancelChaos"], true);
        assert_eq!(captured_cfg["seedEntropy"], true);
        assert_eq!(captured_cfg["spuriousWakeups"], true);
        assert_eq!(captured_cfg["staleReads"], true);
        assert_eq!(captured_cfg["timeoutChaos"], true);
        assert_eq!(captured_cfg["interruptChaos"], true);

        // Replay inherits the exact same opt-in settings from parent RunRecord.
        let replay_args = ReplayArgs {
            run_id: parent.run_id.clone(),
            store: Some(store_path.clone()),
            debug: false,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            json: false,
        };
        assert_eq!(handle_replay(&replay_args, &backend).unwrap(), 0);

        // Fork inherits the exact same opt-in settings from parent RunRecord.
        let fork_args = ForkArgs {
            run_id: parent.run_id.clone(),
            step_pos: Some(0),
            from_flag: None,
            seed: Some(1),
            strategy: None,
            depth: None,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            debug: false,
            snapshot: SnapshotCliArgs::default(),
            store: Some(store_path.clone()),
            json: false,
        };
        assert_eq!(handle_fork(&fork_args, &backend).unwrap(), 0);

        let all_runs = store.list_runs(None, None, 10).unwrap();
        assert_eq!(all_runs.len(), 3);
        for rec in &all_runs {
            assert!(rec.detect_external_io);
            assert!(rec.fail_on_external_io);
            assert_eq!(
                rec.fault_inject,
                vec!["net-error".to_string(), "proc-latency".to_string()]
            );
            assert_eq!(rec.granularity, "sync");
            assert_eq!(rec.perturbations, expected_perturbations);
            let (_, rdir) = store.resolve_run(&rec.run_id).unwrap();
            let rcfg: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(rdir.join("captured_config.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(rcfg["clockChaos"], true);
            assert_eq!(rcfg["clockEpoch"], "midnight");
            assert_eq!(rcfg["clockEpochPreset"], "midnight");
            assert_eq!(rcfg["testOrderSeed"], 77);
            assert_eq!(rcfg["spuriousWakeups"], true);
            assert_eq!(rcfg["staleReads"], true);
            assert_eq!(rcfg["timeoutChaos"], true);
            assert_eq!(rcfg["interruptChaos"], true);
        }
    }

    #[test]
    fn events_and_ls_exit_cleanly_on_broken_pipe() {
        struct BrokenPipeAfter {
            remaining_bytes: usize,
            writes: usize,
        }
        impl Write for BrokenPipeAfter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                if self.remaining_bytes == 0 {
                    return Err(std::io::Error::from(ErrorKind::BrokenPipe));
                }
                let n = buf.len().min(self.remaining_bytes);
                self.remaining_bytes -= n;
                if n == 0 {
                    Err(std::io::Error::from(ErrorKind::BrokenPipe))
                } else {
                    Ok(n)
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::from(ErrorKind::BrokenPipe))
            }
        }

        let events = vec![
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: String::new(),
                res: String::new(),
                detail: "ok".to_string(),
            },
            CanonicalEvent {
                step: 1,
                t: 10,
                tid: "T1".to_string(),
                kind: EventKind::SyncAcquire,
                op: "lock".to_string(),
                loc: "App.java:12".to_string(),
                res: "M1".to_string(),
                detail: String::new(),
            },
        ];

        let mut writer = BrokenPipeAfter {
            remaining_bytes: 16,
            writes: 0,
        };
        write_events_output(&events, None, false, &mut writer).unwrap();
        write_events_output(&events, None, true, &mut writer).unwrap();

        let rec = RunRecord {
            format_version: 1,
            run_id: "run001".to_string(),
            parent_run_id: None,
            fork_from_step: None,
            runtime: RuntimeKind::Jvm,
            runtime_version: "17".to_string(),
            target: "SampleTest".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            exit_code: 0,
            steps: 10,
            virtual_time_ns: 100,
            status: RunStatus::Pass,
            failure: None,
            event_count: 2,
            event_hash: "sha256:abc".to_string(),
            inputs_hash: "sha256:def".to_string(),
            command: vec![],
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
        let mut ls_writer = BrokenPipeAfter {
            remaining_bytes: 20,
            writes: 0,
        };
        write_ls_output(std::slice::from_ref(&rec), Path::new("/tmp/runs"), false, &mut ls_writer).unwrap();
        write_ls_output(&[], Path::new("/tmp/runs"), false, &mut ls_writer).unwrap();

        let mut fail_rec = rec.clone();
        fail_rec.run_id = "fail001".to_string();
        fail_rec.status = RunStatus::Fail;
        fail_rec.exit_code = 1;
        fail_rec.failure = Some(rewind_core::schema::FailureInfo {
            kind: "assertion_failed".to_string(),
            message: "expected 1".to_string(),
            step: Some(2),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: Some(rewind_core::schema::DivergenceInfo {
                step: 2,
                expected: "a".to_string(),
                actual: "b".to_string(),
            }),
        });
        let batch = CheckBatchResult {
            records: vec![rec.clone(), fail_rec.clone()],
            retained_passing: vec![rec.clone()],
            failed_runs: vec![fail_rec.clone()],
        };
        let mut check_text_writer = BrokenPipeAfter {
            remaining_bytes: 24,
            writes: 0,
        };
        write_check_output(
            &batch,
            None,
            None,
            None,
            None,
            "rewindjvm",
            false,
            &mut check_text_writer,
        )
        .unwrap();
        let mut check_json_writer = BrokenPipeAfter {
            remaining_bytes: 24,
            writes: 0,
        };
        write_check_output(
            &batch,
            None,
            None,
            None,
            None,
            "rewindjvm",
            true,
            &mut check_json_writer,
        )
        .unwrap();

        let mut replay_writer = BrokenPipeAfter {
            remaining_bytes: 16,
            writes: 0,
        };
        write_replay_output("run001", Some(true), &rec, true, None, false, &mut replay_writer).unwrap();
        write_replay_output("run001", Some(true), &rec, true, None, true, &mut replay_writer).unwrap();
        let mut div_rec = fail_rec.clone();
        div_rec.status = RunStatus::Divergence;
        write_replay_output("run001", Some(true), &div_rec, false, None, false, &mut replay_writer).unwrap();

        let mut fork_writer = BrokenPipeAfter {
            remaining_bytes: 16,
            writes: 0,
        };
        write_fork_output("run001", 2, &fail_rec, None, false, &mut fork_writer).unwrap();
        write_fork_output("run001", 2, &fail_rec, None, true, &mut fork_writer).unwrap();
    }

    #[test]
    fn fork_preserves_conflict_strategy_from_parent() {
        use crate::cli::CliGranularity;
        use rewind_core::runner::WorkerCommand;
        use std::path::{Path, PathBuf};

        struct DummyAdapter;
        impl WorkerAdapter for DummyAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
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
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct DummyBackend;
        impl CliBackend for DummyBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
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
                Ok((Box::new(DummyAdapter), "pytest".to_string(), "line".to_string()))
            }
        }

        let dir = TempDir::new();
        let store = RunStore::new(dir.path().join("runs"));
        for (idx, parent_strategy) in [
            StrategyKind::Conflict,
            StrategyKind::Starve,
            StrategyKind::Exhaustive,
            StrategyKind::Guided,
        ]
        .into_iter()
        .enumerate()
        {
            let (parent_id, parent_dir) = store
                .allocate_run_dir(&format!("parent{idx:02}"))
                .unwrap();
            let parent = RunRecord {
                format_version: 1,
                run_id: parent_id.clone(),
                runtime: RuntimeKind::Python,
                runtime_version: "3.12.0".to_string(),
                target: "t.py::test_fn".to_string(),
                command: vec![],
                inputs_hash: "sha256:00".to_string(),
                strategy: parent_strategy,
                seed: 0,
                depth: 3,
                max_steps: 100,
                timeout_virtual_ns: 1_000_000_000,
                parent_run_id: None,
                fork_from_step: None,
                status: RunStatus::Pass,
                exit_code: 0,
                steps: 0,
                virtual_time_ns: 0,
                event_count: 1,
                event_hash: "sha256:11".to_string(),
                failure: None,
                started_at_utc: "2026-12-09T00:00:00Z".to_string(),
                duration_ms: 1,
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
            store.write_run_record(&parent_dir, &parent).unwrap();
            std::fs::write(
                parent_dir.join("events.jsonl"),
                "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n",
            )
            .unwrap();

            let fork_args = ForkArgs {
                run_id: parent_id,
                step_pos: Some(0),
                from_flag: None,
                seed: Some(1),
                strategy: None,
                depth: None,
                max_steps: None,
                timeout_virtual: None,
                wall_timeout: None,
                granularity: Some(CliGranularity::Full),
                debug: false,
                snapshot: SnapshotCliArgs::default(),
                store: Some(PathBuf::from(store.root())),
                json: false,
            };
            let outcome = execute_fork_with_backend(
                &fork_args,
                &DummyBackend,
                &store,
                &parent,
                parent_dir,
                0,
            )
            .unwrap();
            assert_eq!(outcome.run.strategy, parent_strategy);
        }
    }

    #[test]
    fn all_deterministic_and_strategy_all_wire_portfolio_flags_and_inputs_hash() {
        use crate::cli::{CliClockEpoch, CliGranularity, CliStrategy, PerturbationArgs};
        use rewind_core::hash::sha256_hex;
        use rewind_core::schema::ClockEpoch;

        struct HashBackend;
        impl CliBackend for HashBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                let perturbations = args.resolved_perturbations();
                let encoded = serde_json::to_vec(&perturbations)?;
                let inputs_hash = format!("sha256:{}", sha256_hex(&encoded));
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Python,
                    runtime_version: "3.12.0".to_string(),
                    target: "tests/test_det.py::test_fn".to_string(),
                    target_kind: "pytest".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash,
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations,
                    adapter: Box::new(EchoConfigAdapter),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(EchoConfigAdapter),
                    "pytest".to_string(),
                    "line".to_string(),
                ))
            }
        }

        let base_args = |strategy: CliStrategy, all_deterministic: bool, store_path: PathBuf| CheckArgs {
            seeds: 6,
            seed: 0,
            strategy,
            depth: 3,
            max_preemptions: 2,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Full,
            keep_passing: 6,
            jobs: Some(1),
            debug: false,
            store: Some(store_path),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: false,
            replay_failures_first: None,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            all_deterministic,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            no_warm_pool: false,
            perturbations: PerturbationArgs::default(),
            target: vec!["tests/test_det.py::test_fn".to_string()],
        };

        // 1. `--all-deterministic` enables exact 6 zero-false-positive flags, leaves adversarial false,
        //    preserves extra flags, runs portfolio, and updates inputsHash.
        let dir_det = TempDir::new();
        let mut det_args = base_args(CliStrategy::Pct, true, dir_det.path().join("runs"));
        det_args.perturbations.clock_epoch = Some(CliClockEpoch::Midnight);
        let outcome_det = execute_check_with_backend(&det_args, &HashBackend).unwrap();
        assert_eq!(outcome_det.batch.records.len(), 6);
        let strategies: Vec<StrategyKind> =
            outcome_det.batch.records.iter().map(|r| r.strategy).collect();
        assert_eq!(
            strategies,
            vec![
                StrategyKind::Pct,
                StrategyKind::Wakeup,
                StrategyKind::PctSync,
                StrategyKind::Conflict,
                StrategyKind::Starve,
                StrategyKind::Pct,
            ]
        );
        let p = &outcome_det.batch.records[0].perturbations;
        assert!(p.spurious_wakeups);
        assert!(p.stale_reads);
        assert!(p.listdir_shuffle);
        assert!(p.detect_lock_cycles);
        assert!(p.detect_races);
        assert!(p.check_state_leak);
        assert!(p.collection_shuffle);
        assert!(p.check_static_mutation);
        assert!(p.detect_port_leaks);
        assert!(p.detect_check_then_act);
        assert_eq!(p.clock_epoch, Some(ClockEpoch::Midnight));
        assert!(p.seed_entropy);

        // Opt-in and adversarial flags must remain false/empty.
        assert!(!p.detect_fragile_asserts);
        assert!(!p.shuffle_classpath);
        assert!(!p.timeout_chaos);
        assert!(!p.interrupt_chaos);
        assert!(!p.cancel_chaos);
        assert!(!p.clock_chaos);
        assert!(!p.scrub_env);
        assert!(!p.gc_chaos);
        assert!(!p.hermetic_fs);
        assert!(!p.fail_on_unhermetic_fs);
        assert!(!p.detect_subprocess);
        assert!(!p.check_resource_leaks);
        assert!(outcome_det.batch.records[0].fault_inject.is_empty());

        // Compare inputsHash against baseline without `--all-deterministic`.
        let dir_plain = TempDir::new();
        let plain_args = base_args(CliStrategy::Pct, false, dir_plain.path().join("runs"));
        let outcome_plain = execute_check_with_backend(&plain_args, &HashBackend).unwrap();
        assert_ne!(
            outcome_det.batch.records[0].inputs_hash,
            outcome_plain.batch.records[0].inputs_hash
        );

        // 2. `--all-deterministic --strategy starve` uses single strategy while still setting the 6 flags.
        let dir_single = TempDir::new();
        let single_args = base_args(CliStrategy::Starve, true, dir_single.path().join("runs"));
        let outcome_single = execute_check_with_backend(&single_args, &HashBackend).unwrap();
        assert!(outcome_single
            .batch
            .records
            .iter()
            .all(|r| r.strategy == StrategyKind::Starve && r.perturbations.detect_races));

        // 3. `--strategy all` runs portfolio without forcing extra perturbation flags.
        let dir_all = TempDir::new();
        let all_args = base_args(CliStrategy::All, false, dir_all.path().join("runs"));
        let outcome_all = execute_check_with_backend(&all_args, &HashBackend).unwrap();
        let all_strategies: Vec<StrategyKind> =
            outcome_all.batch.records.iter().map(|r| r.strategy).collect();
        assert_eq!(
            all_strategies,
            vec![
                StrategyKind::Pct,
                StrategyKind::Wakeup,
                StrategyKind::PctSync,
                StrategyKind::Conflict,
                StrategyKind::Starve,
                StrategyKind::Pct,
            ]
        );
        assert_eq!(
            outcome_all.batch.records[0].perturbations,
            PerturbationConfig {
                target_kind: Some("pytest".to_string()),
                preempt_on: Some("line".to_string()),
                ..PerturbationConfig::default()
            }
        );
        assert_eq!(
            outcome_all.batch.records[0].inputs_hash,
            outcome_plain.batch.records[0].inputs_hash
        );
    }

    #[test]
    fn check_no_cache_flag_bypasses_result_cache() {
        use crate::cli::{CliGranularity, CliStrategy, PerturbationArgs};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct CountingAdapter {
            invocations: Arc<AtomicUsize>,
        }

        impl WorkerAdapter for CountingAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<rewind_core::runner::WorkerCommand> {
                self.invocations.fetch_add(1, Ordering::SeqCst);
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":1,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":"ok"}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":1,"failure":null,"targetReached":true}
EOF
"#;
                Ok(rewind_core::runner::WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct CountingBackend {
            invocations: Arc<AtomicUsize>,
        }

        impl CliBackend for CountingBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Python,
                    runtime_version: "3.12.0".to_string(),
                    target: "tests/test_cache.py::test_fn".to_string(),
                    target_kind: "pytest".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:cache_test".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.resolved_perturbations(),
                    adapter: Box::new(CountingAdapter {
                        invocations: Arc::clone(&self.invocations),
                    }),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        let invocations = Arc::new(AtomicUsize::new(0));
        let backend = CountingBackend {
            invocations: Arc::clone(&invocations),
        };

        let make_args = |no_cache: bool| CheckArgs {
            seeds: 1,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_preemptions: 2,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Full,
            keep_passing: 1,
            jobs: Some(1),
            debug: false,
            store: Some(store_path.clone()),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache,
            replay_failures_first: None,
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
            target: vec!["tests/test_cache.py::test_fn".to_string()],
        };

        // First run populates the cache (1 worker invocation).
        let first = execute_check_with_backend(&make_args(false), &backend).unwrap();
        assert_eq!(first.batch.records.len(), 1);
        assert_eq!(invocations.load(Ordering::SeqCst), 1);

        // Second run with caching enabled hits the cache (0 new worker invocations).
        let second = execute_check_with_backend(&make_args(false), &backend).unwrap();
        assert_eq!(second.batch.records.len(), 1);
        assert_eq!(invocations.load(Ordering::SeqCst), 1);

        // Third run with `--no-cache` bypasses the cache (worker runs again).
        let third = execute_check_with_backend(&make_args(true), &backend).unwrap();
        assert_eq!(third.batch.records.len(), 1);
        assert_eq!(invocations.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn check_exhaustive_guided_and_clustering_wire_outcome_and_summaries() {
        use crate::cli::{CliGranularity, CliStrategy, PerturbationArgs};

        struct OrderingAdapter;
        impl WorkerAdapter for OrderingAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<rewind_core::runner::WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")
if [ $((seed % 2)) -eq 0 ]; then
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":1,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Counter.java:10","res":"count","detail":""}
{"step":2,"t":2,"tid":"T2","kind":"MEM_READ","op":"read","loc":"Counter.java:20","res":"count","detail":""}
{"step":3,"t":3,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":3,"virtualTimeNs":3,"failure":null}
EOF
else
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":1,"tid":"T2","kind":"MEM_READ","op":"read","loc":"Counter.java:20","res":"count","detail":""}
{"step":2,"t":2,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Counter.java:10","res":"count","detail":""}
{"step":3,"t":3,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":"fail"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":3,"virtualTimeNs":3,"failure":{"kind":"assertion_failed","message":"java.lang.AssertionError: lost update\n\tat CounterTest.test(CounterTest.java:42)","step":3,"thread":"T0"}}
EOF
fi
"#;
                Ok(rewind_core::runner::WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct OrderingBackend;
        impl CliBackend for OrderingBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Jvm,
                    runtime_version: "21".to_string(),
                    target: "CounterTest".to_string(),
                    target_kind: "junit".to_string(),
                    preempt_on: "sync".to_string(),
                    inputs_hash: "sha256:ordering".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.resolved_perturbations(),
                    adapter: Box::new(OrderingAdapter),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(OrderingAdapter),
                    "junit".to_string(),
                    "sync".to_string(),
                ))
            }
        }

        let make_args = |strategy: CliStrategy, seeds: u64, max_preemptions: u32, store: PathBuf| CheckArgs {
            seeds,
            seed: 0,
            strategy,
            depth: 3,
            max_preemptions,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Full,
            keep_passing: 4,
            jobs: Some(1),
            debug: false,
            store: Some(store),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: true,
            replay_failures_first: None,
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
            target: vec!["CounterTest".to_string()],
        };

        // 1. Exhaustive strategy with `--max-preemptions 1` on a passing target.
        // Like a real worker, record a complete (here: empty) decision manifest; without one
        // exhaustive coverage must not be certified.
        struct ManifestEchoAdapter;
        impl WorkerAdapter for ManifestEchoAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<rewind_core::runner::WorkerCommand> {
                std::fs::write(
                    run_dir.join("branch_points.json"),
                    r#"{"schemaVersion":"rewind-branch-points/v1","totalBranchPoints":0,"truncated":false,"branchPoints":[]}"#,
                )?;
                EchoConfigAdapter.build_command(req, run_dir, config_path)
            }
        }

        struct PassingBackend;
        impl CliBackend for PassingBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }
            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Jvm,
                    runtime_version: "21".to_string(),
                    target: "CounterPassTest".to_string(),
                    target_kind: "junit".to_string(),
                    preempt_on: "sync".to_string(),
                    inputs_hash: "sha256:passing".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.resolved_perturbations(),
                    adapter: Box::new(ManifestEchoAdapter),
                })
            }
            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }

        let dir_ex = TempDir::new();
        let ex_args = make_args(CliStrategy::Exhaustive, 4, 1, dir_ex.path().join("runs"));
        let ex_outcome = execute_check_with_backend(&ex_args, &PassingBackend).unwrap();
        let ex_report = ex_outcome.exhaustive.as_ref().expect("exhaustive report");
        assert_eq!(ex_report.max_preemptions, 1);
        // `--seeds` is the exhaustive budget as given (no 50 -> 256 rewrite here).
        assert_eq!(ex_report.max_runs, 4);
        assert!(ex_report.explored >= 1);
        assert!(ex_report.exhaustive_proven);
        assert!(ex_outcome.guided.is_none());
        assert!(ex_outcome.clustering.is_none());

        let mut ex_text = Vec::new();
        write_check_output(
            &ex_outcome.batch,
            ex_outcome.analysis.as_ref(),
            ex_outcome.exhaustive.as_ref(),
            ex_outcome.guided.as_ref(),
            ex_outcome.clustering.as_ref(),
            "rewindjvm",
            false,
            &mut ex_text,
        )
        .unwrap();
        let ex_text_str = String::from_utf8(ex_text).unwrap();
        assert!(ex_text_str.contains("exhaustive (max_preemptions=1):"));
        assert!(ex_text_str.contains("explored="));
        assert!(ex_text_str.contains("pruned_equivalent="));
        assert!(ex_text_str.contains("pruned_bound="));
        assert!(ex_text_str.contains("exhaustive_proven=true"));

        let mut ex_json = Vec::new();
        write_check_output(
            &ex_outcome.batch,
            ex_outcome.analysis.as_ref(),
            ex_outcome.exhaustive.as_ref(),
            ex_outcome.guided.as_ref(),
            ex_outcome.clustering.as_ref(),
            "rewindjvm",
            true,
            &mut ex_json,
        )
        .unwrap();
        let ex_parsed: serde_json::Value = serde_json::from_slice(&ex_json).unwrap();
        assert_eq!(ex_parsed["exhaustive"]["maxPreemptions"], 1);
        assert!(ex_parsed.get("guided").is_none());
        assert!(ex_parsed.get("clustering").is_none());

        // 2. Guided strategy.
        let dir_gd = TempDir::new();
        let gd_args = make_args(CliStrategy::Guided, 4, 2, dir_gd.path().join("runs"));
        let gd_outcome = execute_check_with_backend(&gd_args, &OrderingBackend).unwrap();
        let gd_report = gd_outcome.guided.as_ref().expect("guided report");
        assert!(gd_report.unique_edges >= 1);
        assert!(gd_report.corpus_size >= 1);
        assert!(gd_outcome.exhaustive.is_none());

        let mut gd_text = Vec::new();
        write_check_output(
            &gd_outcome.batch,
            gd_outcome.analysis.as_ref(),
            gd_outcome.exhaustive.as_ref(),
            gd_outcome.guided.as_ref(),
            gd_outcome.clustering.as_ref(),
            "rewindjvm",
            false,
            &mut gd_text,
        )
        .unwrap();
        let gd_text_str = String::from_utf8(gd_text).unwrap();
        assert!(gd_text_str.contains("guided: unique_causal_edges="));
        assert!(gd_text_str.contains("corpus_size="));

        // 3. Failure clustering and top ordering predicate summary.
        let dir_cl = TempDir::new();
        let cl_args = make_args(CliStrategy::Pct, 4, 2, dir_cl.path().join("runs"));
        let cl_outcome = execute_check_with_backend(&cl_args, &OrderingBackend).unwrap();
        assert_eq!(cl_outcome.batch.failed_runs.len(), 2);
        let cl_report = cl_outcome.clustering.as_ref().expect("cluster report");
        assert_eq!(cl_report.distinct_bugs, 1);
        assert_eq!(cl_report.failing_runs, 2);
        assert_eq!(cl_report.summary, "1 distinct bugs across 2 failing seeds");
        assert!(!cl_report.ordering_predicates.is_empty());

        let mut cl_text = Vec::new();
        write_check_output(
            &cl_outcome.batch,
            cl_outcome.analysis.as_ref(),
            cl_outcome.exhaustive.as_ref(),
            cl_outcome.guided.as_ref(),
            cl_outcome.clustering.as_ref(),
            "rewindjvm",
            false,
            &mut cl_text,
        )
        .unwrap();
        let cl_text_str = String::from_utf8(cl_text).unwrap();
        assert!(cl_text_str.contains("1 distinct bugs across 2 failing seeds"));
        assert!(cl_text_str.contains("top ordering predicate:"));

        let mut cl_json = Vec::new();
        write_check_output(
            &cl_outcome.batch,
            cl_outcome.analysis.as_ref(),
            cl_outcome.exhaustive.as_ref(),
            cl_outcome.guided.as_ref(),
            cl_outcome.clustering.as_ref(),
            "rewindjvm",
            true,
            &mut cl_json,
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&cl_json).unwrap();
        assert_eq!(
            parsed["clustering"]["summary"],
            "1 distinct bugs across 2 failing seeds"
        );
        assert!(parsed.get("exhaustive").is_none());
        assert!(parsed.get("guided").is_none());
    }

    #[test]
    fn check_and_replay_outputs_include_distinct_schedules_and_non_replayable_notes() {
        let mut rec1 = RunRecord {
            format_version: 1,
            run_id: "r1".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "T".to_string(),
            command: vec![],
            inputs_hash: "sha256:in".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 5,
            virtual_time_ns: 0,
            event_count: 5,
            event_hash: "sha256:h1".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
        let mut rec2 = rec1.clone();
        rec2.run_id = "r2".to_string();
        rec2.seed = 1;
        // Same event_hash as rec1 => still 1 distinct schedule so far.
        let mut rec3 = rec1.clone();
        rec3.run_id = "r3".to_string();
        rec3.seed = 2;
        rec3.status = RunStatus::Fail;
        rec3.event_hash = "sha256:h2".to_string();
        rec3.replayable = Some(false);

        let batch = CheckBatchResult {
            records: vec![rec1.clone(), rec2, rec3.clone()],
            retained_passing: vec![rec1.clone()],
            failed_runs: vec![rec3.clone()],
        };
        assert_eq!(count_distinct_schedules(&batch.records), 2);

        let mut text_buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindjvm", false, &mut text_buf)
            .unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("3 schedules (2 distinct): 2 passed, 1 failed"), "text: {text}");
        assert!(text.contains("(non-replayable: unmanaged block)"), "text: {text}");

        let mut json_buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindjvm", true, &mut json_buf)
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["totalSchedules"], 3);
        assert_eq!(val["distinctSchedules"], 2);

        let mut replay_buf = Vec::new();
        rec1.replayable = Some(false);
        write_replay_output("r1", Some(false), &rec1, true, None, false, &mut replay_buf).unwrap();
        let replay_txt = String::from_utf8(replay_buf).unwrap();
        assert!(replay_txt.contains("(non-replayable: unmanaged block)"), "replay: {replay_txt}");
    }

    fn make_test_run_record(run_id: &str, seed: u64, status: RunStatus, steps: u64, event_hash: &str) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "SampleTest".to_string(),
            command: vec![],
            inputs_hash: "sha256:in".to_string(),
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps,
            virtual_time_ns: 0,
            event_count: if steps > 0 { steps } else { 1 },
            event_hash: event_hash.to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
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
        }
    }

    #[test]
    fn wall_timeout_environment_failure_shows_first_reason_without_boundary_guess() {
        let mut wt = make_test_run_record("wt", 0, RunStatus::Timeout, 0, "sha256:wt");
        wt.exit_code = 124;
        wt.failure = Some(rewind_core::schema::FailureInfo {
            kind: "wall_timeout".to_string(),
            message: "wall-clock timeout of 120000ms exceeded during setup (test framework discovery / class \
                      loading; target not started) after 100000 scheduler steps; T1 \"main\" at \
                      nonapi.io.github.classgraph.Scanner.scan(Scanner.java:1)"
                .to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });
        let batch = CheckBatchResult {
            records: vec![wt],
            retained_passing: vec![],
            failed_runs: vec![],
        };
        let mut buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewind", false, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("1 environment failures"), "text: {text}");
        assert!(
            text.contains(
                "\n  first: wall_timeout: wall-clock timeout of 120000ms exceeded during setup (test framework \
                 discovery / class loading; target not started) after 100000 scheduler steps; T1 \"main\" at \
                 nonapi.io.github.classgraph.Scanner.scan(Scanner.java:1)\n"
            ),
            "text: {text}"
        );
        assert!(!text.contains("threads may have run outside"), "text: {text}");
    }

    #[test]
    fn zero_step_runs_yield_zero_distinct_schedules_and_warning_without_ci_bound() {
        let r1 = make_test_run_record("z1", 0, RunStatus::Pass, 0, "sha256:empty");
        let r2 = make_test_run_record("z2", 1, RunStatus::Pass, 0, "sha256:empty2");
        let batch = CheckBatchResult {
            records: vec![r1.clone(), r2],
            retained_passing: vec![r1],
            failed_runs: vec![],
        };

        assert_eq!(count_distinct_schedules(&batch.records), 0);
        assert_eq!(count_zero_step_runs(&batch.records), 2);
        assert_eq!(count_harness_errors(&batch.records), 0);

        let mut text_buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindjvm", false, &mut text_buf)
            .unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(
            text.contains("0 distinct schedules explored (0 scheduling steps recorded — threads may have run outside the managed boundary)"),
            "text: {text}"
        );
        assert!(!text.contains("95% CI:"), "zero-step must not emit CI bound: {text}");

        let mut json_buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindjvm", true, &mut json_buf)
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["distinctSchedules"], 0);
        assert_eq!(val["zeroStepRuns"], 2);
        assert_eq!(val["harnessErrors"], 0);
        assert!(val.get("confidenceBound95").is_none());
    }

    #[test]
    fn harness_errors_excluded_from_failed_counted_in_harness_errors_and_printed_clearly() {
        let pass_rec = make_test_run_record("p1", 0, RunStatus::Pass, 4, "sha256:h1");
        let mut he_rec = make_test_run_record("h1", 1, RunStatus::HarnessError, 0, "sha256:he");
        he_rec.failure = Some(rewind_core::schema::FailureInfo {
            kind: "agent_bootstrap_error".to_string(),
            message: "failed to attach javaagent".to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });

        let batch = CheckBatchResult {
            records: vec![pass_rec.clone(), he_rec.clone()],
            retained_passing: vec![pass_rec],
            failed_runs: vec![],
        };

        assert_eq!(count_distinct_schedules(&batch.records), 1);
        assert_eq!(count_zero_step_runs(&batch.records), 0);
        assert_eq!(count_harness_errors(&batch.records), 1);

        let mut text_buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindjvm", false, &mut text_buf)
            .unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("1 passed, 0 failed"), "text: {text}");
        assert!(
            text.contains("1 harness errors (agent/worker failed before test ran; not a test bug)"),
            "text: {text}"
        );
        assert!(text.contains("failed to attach javaagent"), "text: {text}");
        assert!(!text.contains("95% CI:"), "harness error must suppress CI bound: {text}");

        let mut json_buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindjvm", true, &mut json_buf)
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["passed"], 1);
        assert_eq!(val["failed"], 0);
        assert_eq!(val["harnessErrors"], 1);
        assert_eq!(val["harnessErrorRuns"].as_array().unwrap().len(), 1);
        assert!(val.get("confidenceBound95").is_none());
    }

    #[test]
    fn clean_non_zero_step_check_reports_95_ci_bound() {
        let records: Vec<RunRecord> = (0..50)
            .map(|i| {
                make_test_run_record(
                    &format!("p{i:02}"),
                    i,
                    RunStatus::Pass,
                    5,
                    &format!("sha256:h{}", i % 5),
                )
            })
            .collect();
        let batch = CheckBatchResult {
            retained_passing: vec![records[0].clone()],
            failed_runs: vec![],
            records,
        };

        let mut text_buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindpy", false, &mut text_buf)
            .unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(
            text.contains("50 schedules (5 distinct): 50 passed, 0 failed (95% CI: failure rate < 5.8%)"),
            "text: {text}"
        );

        let mut json_buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindpy", true, &mut json_buf)
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["passed"], 50);
        assert_eq!(val["failed"], 0);
        let ci = val["confidenceBound95"].as_f64().expect("confidenceBound95");
        assert!((ci - 0.058_155).abs() < 0.001, "unexpected ci={ci}");
    }

    #[test]
    fn unmanaged_threads_observed_emits_warning_and_json_field_and_confidence_warning_prints() {
        let mut r1 = make_test_run_record("p1", 0, RunStatus::Pass, 5, "sha256:h1");
        r1.unmanaged_threads_observed = Some(1);
        r1.unmanaged_thread_names = Some(vec!["ForkJoinPool-1".to_string()]);

        let mut r2 = make_test_run_record("f1", 1, RunStatus::Fail, 6, "sha256:h2");
        r2.unmanaged_threads_observed = Some(3);
        r2.unmanaged_thread_names = Some(vec![
            "AsyncWorker".to_string(),
            "ForkJoinPool-1".to_string(),
        ]);
        r2.failure = Some(rewind_core::schema::FailureInfo {
            kind: "assertion".to_string(),
            message: "race".to_string(),
            step: Some(4),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });

        let (max_unmanaged, names) = summarize_unmanaged_threads(&[r1.clone(), r2.clone()]);
        assert_eq!(max_unmanaged, 3);
        assert_eq!(names, vec!["AsyncWorker".to_string(), "ForkJoinPool-1".to_string()]);

        let batch = CheckBatchResult {
            records: vec![r1.clone(), r2.clone()],
            retained_passing: vec![r1],
            failed_runs: vec![r2],
        };
        let analysis = AnalysisResult {
            failing_run_id: "f1".to_string(),
            deciding_step: Some(0),
            deciding_range: None,
            deciding_event: None,
            passing_fork_run_id: None,
            passing_fork_step: None,
            first_divergence: None,
            samples_executed: 24,
            confidence_warning: Some(
                "Run 'f1' observed 3 unmanaged thread(s); schedule attribution may be incomplete."
                    .to_string(),
            ),
        };

        let mut text_buf = Vec::new();
        write_check_output(
            &batch,
            Some(&analysis),
            None,
            None,
            None,
            "rewindjvm",
            false,
            &mut text_buf,
        )
        .unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(
            text.contains("warning: Run 'f1' observed 3 unmanaged thread(s); schedule attribution may be incomplete."),
            "text: {text}"
        );
        assert!(
            text.contains("warning: unmanaged threads observed outside scheduler boundary (count=3, threads=[AsyncWorker, ForkJoinPool-1])"),
            "text: {text}"
        );

        let mut json_buf = Vec::new();
        write_check_output(
            &batch,
            Some(&analysis),
            None,
            None,
            None,
            "rewindjvm",
            true,
            &mut json_buf,
        )
        .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["unmanagedThreadsObserved"], 3);
        assert!(val["recommendedVerifySeeds"].as_u64().unwrap() >= 200);
    }

    #[test]
    fn replay_failures_first_prepends_prior_failing_seed_strategy_pairs() {
        use crate::cli::{CliGranularity, CliStrategy, PerturbationArgs};
        use std::sync::{Arc, Mutex};

        struct RecordingAdapter {
            seen: Arc<Mutex<Vec<(u64, StrategyKind)>>>,
        }

        impl WorkerAdapter for RecordingAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<rewind_core::runner::WorkerCommand> {
                self.seen.lock().unwrap().push((req.seed, req.strategy));
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":1,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":1,"failure":null}
EOF
"#;
                Ok(rewind_core::runner::WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct RecordingBackend {
            seen: Arc<Mutex<Vec<(u64, StrategyKind)>>>,
        }

        impl CliBackend for RecordingBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Python,
                    runtime_version: "3.12.0".to_string(),
                    target: "tests/test_prior.py::test_fn".to_string(),
                    target_kind: "pytest".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:prior".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.resolved_perturbations(),
                    adapter: Box::new(RecordingAdapter {
                        seen: Arc::clone(&self.seen),
                    }),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        let store = RunStore::new(store_path.clone());

        // Seed a prior failing run for the exact same (runtime, target) at seed=42, strategy=Starve.
        let (_id, prior_dir) = store.allocate_run_dir("priorfail").unwrap();
        let mut prior_rec =
            make_test_run_record("priorfail", 42, RunStatus::Fail, 3, "sha256:pf");
        prior_rec.runtime = RuntimeKind::Python;
        prior_rec.target = "tests/test_prior.py::test_fn".to_string();
        prior_rec.strategy = StrategyKind::Starve;
        store.write_run_record(&prior_dir, &prior_rec).unwrap();

        let make_args = |replay_failures_first: Option<bool>| CheckArgs {
            seeds: 3,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_preemptions: 2,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Full,
            keep_passing: 3,
            jobs: Some(1),
            debug: false,
            store: Some(store_path.clone()),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: true,
            replay_failures_first,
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
            target: vec!["tests/test_prior.py::test_fn".to_string()],
        };

        // 1. Default (`None`) prepends prior failing (42, Starve) before fresh seeds (0, Pct), (1, Pct).
        let seen_default = Arc::new(Mutex::new(Vec::new()));
        let backend_default = RecordingBackend {
            seen: Arc::clone(&seen_default),
        };
        let outcome = execute_check_with_backend(&make_args(None), &backend_default).unwrap();
        assert_eq!(outcome.replayed_prior_failures, 1);
        assert_eq!(outcome.replayed_prior_seeds, vec![42]);
        let executed = seen_default.lock().unwrap().clone();
        // The canonical calibration run (0, Pct) always executes first (F-UX-07), then the
        // prior pair and the remaining fresh seed.
        assert_eq!(
            executed,
            vec![
                (0, StrategyKind::Pct),
                (42, StrategyKind::Starve),
                (1, StrategyKind::Pct),
            ]
        );

        // 2. Explicit `Some(false)` disables prior failure replay.
        let seen_disabled = Arc::new(Mutex::new(Vec::new()));
        let backend_disabled = RecordingBackend {
            seen: Arc::clone(&seen_disabled),
        };
        let outcome_disabled =
            execute_check_with_backend(&make_args(Some(false)), &backend_disabled).unwrap();
        assert_eq!(outcome_disabled.replayed_prior_failures, 0);
        assert!(outcome_disabled.replayed_prior_seeds.is_empty());
        let executed_disabled = seen_disabled.lock().unwrap().clone();
        assert_eq!(
            executed_disabled,
            vec![
                (0, StrategyKind::Pct),
                (1, StrategyKind::Pct),
                (2, StrategyKind::Pct),
            ]
        );
    }

    #[test]
    fn handle_check_returns_exit_code_1_on_harness_error_and_replay_marks_not_identical() {
        use crate::cli::{CliGranularity, CliStrategy, PerturbationArgs};

        struct HarnessErrAdapter;
        impl WorkerAdapter for HarnessErrAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<rewind_core::runner::WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"err"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"harness_error","exitCode":1,"steps":0,"virtualTimeNs":0,"failure":{"kind":"agent_error","message":"agent attach failed"}}
EOF
"#;
                Ok(rewind_core::runner::WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct HarnessErrBackend;
        impl CliBackend for HarnessErrBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Jvm,
                    runtime_version: "21".to_string(),
                    target: "SampleTest".to_string(),
                    target_kind: "junit".to_string(),
                    preempt_on: "sync".to_string(),
                    inputs_hash: "sha256:he".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.resolved_perturbations(),
                    adapter: Box::new(HarnessErrAdapter),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(HarnessErrAdapter),
                    "junit".to_string(),
                    "sync".to_string(),
                ))
            }
        }

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        let args = CheckArgs {
            seeds: 1,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_preemptions: 2,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Full,
            keep_passing: 1,
            jobs: Some(1),
            debug: false,
            store: Some(store_path.clone()),
            json: true,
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
            target: vec!["SampleTest".to_string()],
        };

        let code = handle_check(&args, &HarnessErrBackend).unwrap();
        assert_eq!(code, 1);

        let store = RunStore::new(store_path.clone());
        let runs = store.list_runs(None, None, 10).unwrap();
        assert_eq!(runs.len(), 1);
        let parent = &runs[0];
        assert_eq!(parent.status, RunStatus::HarnessError);
        let (_, parent_dir) = store.resolve_run(&parent.run_id).unwrap();

        let replay_args = ReplayArgs {
            run_id: parent.run_id.clone(),
            store: Some(store_path),
            debug: false,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            json: false,
        };
        let replay_outcome =
            execute_replay_with_backend(&replay_args, &HarnessErrBackend, &store, parent, parent_dir)
                .unwrap();
        assert!(!replay_outcome.identical);
    }

    #[test]
    fn replay_identity_requires_same_status_and_non_empty_hash() {
        let parent = make_test_run_record("p", 1, RunStatus::Fail, 8, "sha256:abc");
        // Same status, same non-empty hash: identical.
        let same = make_test_run_record("r1", 1, RunStatus::Fail, 8, "sha256:abc");
        assert!(replay_is_identical(&same, &parent));
        // Same hash but a different outcome is not a reproduction.
        let passed = make_test_run_record("r2", 1, RunStatus::Pass, 8, "sha256:abc");
        assert!(!replay_is_identical(&passed, &parent));
        let timed_out = make_test_run_record("r3", 1, RunStatus::Timeout, 8, "sha256:abc");
        assert!(!replay_is_identical(&timed_out, &parent));
        // Empty hashes on both sides used to compare equal; no trace is not identity.
        let parent_empty = make_test_run_record("p2", 1, RunStatus::Fail, 0, "");
        let rec_empty = make_test_run_record("r4", 1, RunStatus::Fail, 0, "");
        assert!(!replay_is_identical(&rec_empty, &parent_empty));
        assert!(!replay_is_identical(&rec_empty, &parent));
        assert!(!replay_is_identical(&same, &parent_empty));
        // Different non-empty hash.
        let other = make_test_run_record("r5", 1, RunStatus::Fail, 8, "sha256:def");
        assert!(!replay_is_identical(&other, &parent));
    }

    #[test]
    fn golden_write_check_output_covers_all_six_outcome_classes_and_why_no_repro() {
        use rewind_core::schema::FailureInfo;

        // 1) Mixed batch containing all 6 OutcomeClass variants.
        let p = make_test_run_record("tp1", 0, RunStatus::Pass, 6, "sha256:tp1");
        let mut f = make_test_run_record("tf1", 1, RunStatus::Fail, 8, "sha256:tf1");
        f.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "expected 2 got 1".to_string(),
            step: Some(7),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let mut inst = make_test_run_record("ia1", 2, RunStatus::UnmanagedError, 4, "sha256:ia1");
        inst.failure = Some(FailureInfo {
            kind: "unmanaged_error".to_string(),
            message: "unmanaged thread blocked".to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });
        let mut env_f = make_test_run_record("ef1", 3, RunStatus::Fail, 3, "sha256:ef1");
        env_f.failure = Some(FailureInfo {
            kind: "bind_collision".to_string(),
            message: "Address already in use".to_string(),
            step: Some(2),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let h_err = make_test_run_record("he1", 4, RunStatus::HarnessError, 0, "sha256:he1");
        let mut tnr = make_test_run_record("tnr1", 5, RunStatus::Pass, 2, "sha256:tnr1");
        tnr.target_reached = Some(false);

        let mixed_records = vec![p.clone(), f.clone(), inst, env_f, h_err, tnr];
        // Only valid runs (tp1, tf1) contribute to distinct_schedules.
        assert_eq!(count_distinct_schedules(&mixed_records), 2);
        assert_eq!(count_harness_errors(&mixed_records), 1);

        let mixed_batch = CheckBatchResult {
            records: mixed_records,
            retained_passing: vec![p],
            failed_runs: vec![f],
        };

        let mut mixed_txt = Vec::new();
        write_check_output(
            &mixed_batch,
            None,
            None,
            None,
            None,
            "rewindpy",
            false,
            &mut mixed_txt,
        )
        .unwrap();
        let mixed_str = String::from_utf8(mixed_txt).unwrap();
        assert!(mixed_str.contains("1 passed, 1 failed"), "text: {mixed_str}");
        assert!(mixed_str.contains("1 harness errors"), "text: {mixed_str}");
        assert!(mixed_str.contains("1 instrumentation aborts"), "text: {mixed_str}");
        assert!(mixed_str.contains("1 environment failures"), "text: {mixed_str}");
        assert!(mixed_str.contains("1 target-not-reached runs"), "text: {mixed_str}");

        let mut mixed_json = Vec::new();
        write_check_output(
            &mixed_batch,
            None,
            None,
            None,
            None,
            "rewindpy",
            true,
            &mut mixed_json,
        )
        .unwrap();
        let mixed_val: serde_json::Value = serde_json::from_slice(&mixed_json).unwrap();
        assert_eq!(mixed_val["distinctSchedules"], 2);
        assert_eq!(mixed_val["passed"], 1);
        assert_eq!(mixed_val["failed"], 1);
        assert_eq!(mixed_val["harnessErrors"], 1);
        assert_eq!(mixed_val["validRuns"], 2);
        assert_eq!(mixed_val["outcomeBreakdown"]["targetPass"], 1);
        assert_eq!(mixed_val["outcomeBreakdown"]["targetFailure"], 1);
        assert_eq!(mixed_val["outcomeBreakdown"]["instrumentationAbort"], 1);
        assert_eq!(mixed_val["outcomeBreakdown"]["environmentFailure"], 1);
        assert_eq!(mixed_val["outcomeBreakdown"]["harnessError"], 1);
        assert_eq!(mixed_val["outcomeBreakdown"]["targetNotReached"], 1);
        assert!(mixed_val.get("confidenceBound95").is_none());
        assert!(mixed_val.get("whyNoRepro").is_none());

        // 2) Zero-failure batch: 50 TargetPass + non-valid outcomes (excluding HarnessError).
        // confidenceBound95 MUST be computed strictly over validRuns == 50 (not 53),
        // and whyNoRepro + render_control_footer MUST be emitted.
        let mut zero_fail_records: Vec<RunRecord> = (0..50)
            .map(|i| {
                make_test_run_record(
                    &format!("zp{i:02}"),
                    i,
                    RunStatus::Pass,
                    5,
                    &format!("sha256:z{}", i % 5),
                )
            })
            .collect();
        let ia_zero = make_test_run_record("zia", 50, RunStatus::UnmanagedError, 2, "sha256:zia");
        let mut ef_zero = make_test_run_record("zef", 51, RunStatus::Fail, 2, "sha256:zef");
        ef_zero.failure = Some(FailureInfo {
            kind: "bind_collision".to_string(),
            message: "Address already in use".to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });
        let mut tnr_zero = make_test_run_record("ztnr", 52, RunStatus::Pass, 1, "sha256:ztnr");
        tnr_zero.target_reached = Some(false);
        zero_fail_records.push(ia_zero);
        zero_fail_records.push(ef_zero);
        zero_fail_records.push(tnr_zero);

        let zero_fail_batch = CheckBatchResult {
            retained_passing: vec![zero_fail_records[0].clone()],
            failed_runs: vec![],
            records: zero_fail_records,
        };

        let mut zf_txt = Vec::new();
        write_check_output(
            &zero_fail_batch,
            None,
            None,
            None,
            None,
            "rewindpy",
            false,
            &mut zf_txt,
        )
        .unwrap();
        let zf_str = String::from_utf8(zf_txt).unwrap();
        assert!(
            zf_str.contains("53 schedules (5 distinct): 50 passed, 0 failed (95% CI: failure rate < 5.8%)"),
            "text: {zf_str}"
        );
        assert!(zf_str.contains("1 instrumentation aborts"), "text: {zf_str}");
        assert!(zf_str.contains("1 environment failures"), "text: {zf_str}");
        assert!(zf_str.contains("1 target-not-reached runs"), "text: {zf_str}");
        assert!(zf_str.contains("control: target_executed="), "missing control footer: {zf_str}");
        assert!(zf_str.contains("boundaries: external_io="), "missing boundaries footer: {zf_str}");
        assert!(zf_str.contains("next: "), "missing next footer: {zf_str}");

        let mut zf_json = Vec::new();
        write_check_output(
            &zero_fail_batch,
            None,
            None,
            None,
            None,
            "rewindpy",
            true,
            &mut zf_json,
        )
        .unwrap();
        let zf_val: serde_json::Value = serde_json::from_slice(&zf_json).unwrap();
        assert_eq!(zf_val["passed"], 50);
        assert_eq!(zf_val["failed"], 0);
        assert_eq!(zf_val["validRuns"], 50);
        assert_eq!(zf_val["distinctSchedules"], 5);
        let ci = zf_val["confidenceBound95"].as_f64().expect("confidenceBound95");
        let expected_ci_50 = 1.0 - 0.05_f64.powf(1.0 / 50.0);
        assert!(
            (ci - expected_ci_50).abs() < 1e-9,
            "expected ci over 50 valid runs ({expected_ci_50}), got {ci}"
        );
        assert_eq!(zf_val["whyNoRepro"]["scheduleDiversity"]["validRuns"], 50);
        assert_eq!(zf_val["whyNoRepro"]["diagnostics"].as_array().unwrap().len(), 7);
    }

    #[test]
    fn check_output_class_not_found_target_prints_hint_and_classpath_next() {
        let records: Vec<RunRecord> = (0..2)
            .map(|i| {
                let mut r = make_test_run_record(
                    &format!("cnf{i}"),
                    i,
                    RunStatus::Fail,
                    0,
                    "sha256:cnf",
                );
                r.runtime = rewind_core::schema::RuntimeKind::Jvm;
                r.target = "com.example.NopeTest#x".to_string();
                r.target_reached = Some(false);
                r.first_blocker = Some(rewind_core::schema::BlockerInfo {
                    phase: "setup".to_string(),
                    class_name: Some("com.example.NopeTest".to_string()),
                    exception_type: Some("java.lang.ClassNotFoundException".to_string()),
                    message: "com.example.NopeTest".to_string(),
                    stack_top: None,
                });
                r
            })
            .collect();
        let batch = rewind_core::runner::CheckBatchResult {
            retained_passing: vec![],
            failed_runs: vec![],
            records,
        };
        let mut txt = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindjvm", false, &mut txt).unwrap();
        let txt = String::from_utf8(txt).unwrap();
        assert!(txt.contains("2 target-not-reached runs"), "text: {txt}");
        assert!(
            txt.contains("hint: target class com.example.NopeTest is not on the resolved classpath ("),
            "text: {txt}"
        );
        assert!(txt.contains("next: Compile the test classes"), "text: {txt}");

        let mut json = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindjvm", true, &mut json).unwrap();
        let val: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let next = val["whyNoRepro"]["nextCommands"].as_array().unwrap();
        assert!(next[0].as_str().unwrap().contains("Compile the test classes"));
        assert_eq!(
            next.last().unwrap().as_str().unwrap(),
            "rewind triage -- com.example.NopeTest#x"
        );
    }

    #[test]
    fn check_propagates_fault_spec_unmanaged_executor_queue_delay_and_port_isolation_retry() {
        use crate::cli::{CliCommand, CliUnmanagedPolicy, RewindCli};
        use clap::Parser;
        use rewind_core::fault_spec::{FaultAction, FaultBoundary};
        use rewind_core::schema::UnmanagedPolicy;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        #[derive(Clone, Debug, Args)]
        struct EmptyExtra {}

        struct IntegrationAdapter {
            calls: Arc<AtomicUsize>,
        }

        impl WorkerAdapter for IntegrationAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<rewind_core::runner::WorkerCommand> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cp "$cfg" "$run_dir/captured_config.json"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}' > "$run_dir/events.jsonl"
if [ "$REWIND_PORT_ISOLATION" != "1" ]; then
  echo "expected REWIND_PORT_ISOLATION=1" >&2
  exit 2
fi
if [ "$REWIND_PORT_RANGE_START" = "23000" ] && [ "$REWIND_PORT_RANGE_END" = "23031" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"bind_collision","message":"Address already in use on port 23000","step":1,"thread":"T0"}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
  exit 0
fi
"#;
                Ok(rewind_core::runner::WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct IntegrationBackend {
            calls: Arc<AtomicUsize>,
        }

        impl CliBackend for IntegrationBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Jvm,
                    runtime_version: "21".to_string(),
                    target: "PortBindTest".to_string(),
                    target_kind: "junit".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:portiso".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.try_resolved_perturbations()?,
                    adapter: Box::new(IntegrationAdapter {
                        calls: Arc::clone(&self.calls),
                    }),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(IntegrationAdapter {
                        calls: Arc::clone(&self.calls),
                    }),
                    "junit".to_string(),
                    "line".to_string(),
                ))
            }
        }

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        let exec_file = dir.path().join("executors.json");
        std::fs::write(&exec_file, r#"[{"className":"com.example.Pool"}]"#).unwrap();

        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--seeds",
            "1",
            "--jobs",
            "1",
            "--no-cache",
            "--no-analyze",
            "--store",
            store_path.to_str().unwrap(),
            "--unmanaged",
            "adopt",
            "--executor-descriptors",
            exec_file.to_str().unwrap(),
            "--queue-delay-max-ms",
            "40",
            "--fault-spec",
            "http:api.example.com:/v1/pay:1=status_code:503",
            "--port-isolation",
            "--port-range-base",
            "23000",
            "--port-range-size",
            "32",
            "--",
            "PortBindTest",
        ])
        .unwrap();

        let mut check_args = match cli.command {
            CliCommand::Check(c) => c,
            _ => panic!("expected check"),
        };
        assert_eq!(check_args.perturbations.unmanaged, Some(CliUnmanagedPolicy::Adopt));

        let calls = Arc::new(AtomicUsize::new(0));
        let backend = IntegrationBackend {
            calls: Arc::clone(&calls),
        };
        let outcome = execute_check_with_backend(&check_args, &backend).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(outcome.batch.records.len(), 1);
        assert_eq!(outcome.outcome_breakdown.target_pass, 1);
        assert_eq!(outcome.outcome_breakdown.environment_failure, 0);

        let rec = &outcome.batch.records[0];
        assert_eq!(rec.perturbations.unmanaged_policy, Some(UnmanagedPolicy::Adopt));
        assert_eq!(
            rec.perturbations.executor_descriptors.as_deref(),
            Some(
                std::fs::canonicalize(&exec_file)
                    .unwrap()
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(rec.perturbations.queue_delay_max_ms, Some(40));
        assert_eq!(rec.perturbations.fault_specs.len(), 1);
        assert_eq!(rec.perturbations.fault_specs[0].boundary, FaultBoundary::Http);
        assert_eq!(
            rec.perturbations.fault_specs[0].action,
            FaultAction::StatusCode {
                code: "503".to_string()
            }
        );

        let store = RunStore::new(store_path);
        let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
        let captured_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(captured_cfg["unmanagedPolicy"], "adopt");
        assert_eq!(captured_cfg["queueDelayMaxMs"], 40);
        assert_eq!(captured_cfg["faultSpecs"].as_array().unwrap().len(), 1);

        // Invalid --port-range-size 0 fails early before running worker.
        let calls_before = calls.load(Ordering::SeqCst);
        check_args.port_range_size = Some(0);
        let port_err = execute_check_with_backend(&check_args, &backend)
            .err()
            .expect("port-range-size 0 must error");
        assert!(port_err.to_string().contains("--port-range-size"), "{port_err}");
        assert_eq!(calls.load(Ordering::SeqCst), calls_before);

        // Invalid --fault-spec fails early before running worker.
        check_args.port_range_size = Some(32);
        check_args.perturbations.fault_spec = vec!["nonexistent.json".to_string()];
        let fault_err = execute_check_with_backend(&check_args, &backend)
            .err()
            .expect("missing fault spec file must error");
        assert!(fault_err.to_string().contains("fault spec"), "{fault_err}");
        assert_eq!(calls.load(Ordering::SeqCst), calls_before);
    }

    #[test]
    fn execute_fork_forwards_turbo_prefix_until_step_when_snapshot_mode_turbo() {
        use crate::cli::CliSnapshotMode;
        use rewind_core::runner::WorkerCommand;

        struct CaptureAdapter;
        impl WorkerAdapter for CaptureAdapter {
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
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":45,"virtualTimeNs":0,"failure":null}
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

        struct CaptureBackend;
        impl CliBackend for CaptureBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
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
                    Box::new(CaptureAdapter),
                    "junit".to_string(),
                    "line".to_string(),
                ))
            }
        }

        let dir = TempDir::new();
        let store = RunStore::new(dir.path().join("runs"));
        let (parent_id, parent_dir) = store.allocate_run_dir("parent01").unwrap();
        let parent = RunRecord {
            format_version: 1,
            run_id: parent_id.clone(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "com.example.RaceTest".to_string(),
            command: vec![],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 200,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 50,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:11".to_string(),
            failure: None,
            started_at_utc: "2026-12-11T00:00:00Z".to_string(),
            duration_ms: 1,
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
        store.write_run_record(&parent_dir, &parent).unwrap();
        std::fs::write(
            parent_dir.join("events.jsonl"),
            "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n",
        )
        .unwrap();

        let make_fork_args = |snapshot: SnapshotCliArgs| ForkArgs {
            run_id: parent_id.clone(),
            step_pos: Some(42),
            from_flag: None,
            seed: Some(7),
            strategy: None,
            depth: None,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            debug: false,
            snapshot,
            store: Some(store.root().to_path_buf()),
            json: false,
        };

        // Turbo mode above threshold forwards turboPrefixUntilStep = 42.
        let turbo_args = make_fork_args(SnapshotCliArgs {
            snapshot_mode: CliSnapshotMode::Turbo,
            criu_vm: None,
            snapshot_threshold_steps: Some(10),
        });
        let turbo_outcome = execute_fork_with_backend(
            &turbo_args,
            &CaptureBackend,
            &store,
            &parent,
            parent_dir.clone(),
            42,
        )
        .unwrap();
        let (_, turbo_run_dir) = store.resolve_run(&turbo_outcome.run.run_id).unwrap();
        let turbo_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(turbo_run_dir.join("captured_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(turbo_cfg["turboPrefixUntilStep"], 42);

        // Below threshold leaves turboPrefixUntilStep unset.
        let below_args = make_fork_args(SnapshotCliArgs {
            snapshot_mode: CliSnapshotMode::Turbo,
            criu_vm: None,
            snapshot_threshold_steps: Some(100),
        });
        let below_outcome = execute_fork_with_backend(
            &below_args,
            &CaptureBackend,
            &store,
            &parent,
            parent_dir,
            42,
        )
        .unwrap();
        let (_, below_run_dir) = store.resolve_run(&below_outcome.run.run_id).unwrap();
        let below_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(below_run_dir.join("captured_config.json")).unwrap(),
        )
        .unwrap();
        assert!(below_cfg.get("turboPrefixUntilStep").is_none());
    }

    fn build_synthetic_test_class(include_flaky_patterns: bool) -> Vec<u8> {
        struct CpBuilder {
            entries: Vec<Vec<u8>>,
        }
        impl CpBuilder {
            fn new() -> Self {
                Self {
                    entries: Vec::new(),
                }
            }
            fn push(&mut self, raw: Vec<u8>) -> u16 {
                self.entries.push(raw);
                self.entries.len() as u16
            }
            fn utf8(&mut self, s: &str) -> u16 {
                let mut buf = Vec::with_capacity(3 + s.len());
                buf.push(1);
                buf.extend_from_slice(&(s.len() as u16).to_be_bytes());
                buf.extend_from_slice(s.as_bytes());
                self.push(buf)
            }
            fn class(&mut self, name: &str) -> u16 {
                let n = self.utf8(name);
                let mut buf = Vec::with_capacity(3);
                buf.push(7);
                buf.extend_from_slice(&n.to_be_bytes());
                self.push(buf)
            }
            fn nat(&mut self, name: &str, desc: &str) -> u16 {
                let n = self.utf8(name);
                let d = self.utf8(desc);
                let mut buf = Vec::with_capacity(5);
                buf.push(12);
                buf.extend_from_slice(&n.to_be_bytes());
                buf.extend_from_slice(&d.to_be_bytes());
                self.push(buf)
            }
            fn fieldref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
                let c = self.class(owner);
                let nt = self.nat(name, desc);
                let mut buf = Vec::with_capacity(5);
                buf.push(9);
                buf.extend_from_slice(&c.to_be_bytes());
                buf.extend_from_slice(&nt.to_be_bytes());
                self.push(buf)
            }
            fn methodref(&mut self, owner: &str, name: &str, desc: &str) -> u16 {
                let c = self.class(owner);
                let nt = self.nat(name, desc);
                let mut buf = Vec::with_capacity(5);
                buf.push(10);
                buf.extend_from_slice(&c.to_be_bytes());
                buf.extend_from_slice(&nt.to_be_bytes());
                self.push(buf)
            }
        }

        let mut cp = CpBuilder::new();
        let class_name = if include_flaky_patterns {
            "com/example/FlakyTask"
        } else {
            "com/example/CleanHelper"
        };
        let super_name = if include_flaky_patterns {
            "org/gradle/api/DefaultTask"
        } else {
            "java/lang/Object"
        };
        let this_cls = cp.class(class_name);
        let super_cls = cp.class(super_name);
        let field_name = cp.utf8("counter");
        let field_desc = cp.utf8("Ljava/lang/String;");
        let vol_field_name = cp.utf8("hits");
        let vol_field_desc = cp.utf8("I");
        let counter_ref = cp.fieldref(class_name, "counter", "Ljava/lang/String;");
        let hits_ref = cp.fieldref(class_name, "hits", "I");
        let getenv_ref = cp.methodref("java/lang/System", "getenv", "()Ljava/util/Map;");
        let sleep_ref = cp.methodref("java/lang/Thread", "sleep", "(J)V");
        let str_len_ref = cp.methodref("java/lang/String", "length", "()I");
        let run_name = cp.utf8("run");
        let run_desc = cp.utf8("()V");
        let bump_name = cp.utf8("bump");
        let bump_desc = cp.utf8("()V");
        let code_attr_name = cp.utf8("Code");
        let lnt_attr_name = cp.utf8("LineNumberTable");
        let rva_attr_name = cp.utf8("RuntimeVisibleAnnotations");
        let task_action_desc = cp.utf8("Lorg/gradle/api/tasks/TaskAction;");
        let source_file_attr_name = cp.utf8("SourceFile");
        let source_file_val = cp.utf8(if include_flaky_patterns {
            "FlakyTask.java"
        } else {
            "CleanHelper.java"
        });

        let mut code = Vec::new();
        if include_flaky_patterns {
            code.push(0x2a); // aload_0
            code.push(0x01); // aconst_null
            code.push(0xb5); // putfield counter
            code.extend_from_slice(&counter_ref.to_be_bytes());
            code.push(0xb8); // invokestatic System.getenv()Map
            code.extend_from_slice(&getenv_ref.to_be_bytes());
            code.push(0x57); // pop
            code.push(0x0a); // lconst_1
            code.push(0xb8); // invokestatic Thread.sleep(J)V
            code.extend_from_slice(&sleep_ref.to_be_bytes());
            code.push(0x2a); // aload_0
            code.push(0xb4); // getfield counter
            code.extend_from_slice(&counter_ref.to_be_bytes());
            code.push(0xb6); // invokevirtual String.length()I
            code.extend_from_slice(&str_len_ref.to_be_bytes());
            code.push(0x57); // pop
            code.push(0xb1); // return
        } else {
            code.push(0xb1); // return
        }

        let lnt_entries: &[(u16, u16)] = if include_flaky_patterns {
            &[(0, 12), (5, 13), (9, 14), (13, 16), (21, 17)]
        } else {
            &[(0, 5)]
        };
        let mut lnt = Vec::new();
        lnt.extend_from_slice(&lnt_attr_name.to_be_bytes());
        lnt.extend_from_slice(&((2 + 4 * lnt_entries.len()) as u32).to_be_bytes());
        lnt.extend_from_slice(&(lnt_entries.len() as u16).to_be_bytes());
        for &(pc, line) in lnt_entries {
            lnt.extend_from_slice(&pc.to_be_bytes());
            lnt.extend_from_slice(&line.to_be_bytes());
        }

        let mut code_attr = Vec::new();
        code_attr.extend_from_slice(&code_attr_name.to_be_bytes());
        let code_attr_len = 2 + 2 + 4 + code.len() + 2 + 2 + lnt.len();
        code_attr.extend_from_slice(&(code_attr_len as u32).to_be_bytes());
        code_attr.extend_from_slice(&4u16.to_be_bytes());
        code_attr.extend_from_slice(&1u16.to_be_bytes());
        code_attr.extend_from_slice(&(code.len() as u32).to_be_bytes());
        code_attr.extend_from_slice(&code);
        code_attr.extend_from_slice(&0u16.to_be_bytes());
        code_attr.extend_from_slice(&1u16.to_be_bytes());
        code_attr.extend_from_slice(&lnt);

        let mut bump_code = Vec::new();
        bump_code.push(0x2a); // aload_0
        bump_code.push(0x59); // dup
        bump_code.push(0xb4); // getfield hits
        bump_code.extend_from_slice(&hits_ref.to_be_bytes());
        bump_code.push(0x04); // iconst_1
        bump_code.push(0x60); // iadd
        bump_code.push(0xb5); // putfield hits
        bump_code.extend_from_slice(&hits_ref.to_be_bytes());
        bump_code.push(0xb1); // return
        let mut bump_lnt = Vec::new();
        bump_lnt.extend_from_slice(&lnt_attr_name.to_be_bytes());
        bump_lnt.extend_from_slice(&6u32.to_be_bytes());
        bump_lnt.extend_from_slice(&1u16.to_be_bytes());
        bump_lnt.extend_from_slice(&0u16.to_be_bytes());
        bump_lnt.extend_from_slice(&20u16.to_be_bytes());
        let mut bump_code_attr = Vec::new();
        bump_code_attr.extend_from_slice(&code_attr_name.to_be_bytes());
        let bump_code_attr_len = 2 + 2 + 4 + bump_code.len() + 2 + 2 + bump_lnt.len();
        bump_code_attr.extend_from_slice(&(bump_code_attr_len as u32).to_be_bytes());
        bump_code_attr.extend_from_slice(&3u16.to_be_bytes());
        bump_code_attr.extend_from_slice(&1u16.to_be_bytes());
        bump_code_attr.extend_from_slice(&(bump_code.len() as u32).to_be_bytes());
        bump_code_attr.extend_from_slice(&bump_code);
        bump_code_attr.extend_from_slice(&0u16.to_be_bytes());
        bump_code_attr.extend_from_slice(&1u16.to_be_bytes());
        bump_code_attr.extend_from_slice(&bump_lnt);

        let mut rva_attr = Vec::new();
        rva_attr.extend_from_slice(&rva_attr_name.to_be_bytes());
        rva_attr.extend_from_slice(&6u32.to_be_bytes());
        rva_attr.extend_from_slice(&1u16.to_be_bytes());
        rva_attr.extend_from_slice(&task_action_desc.to_be_bytes());
        rva_attr.extend_from_slice(&0u16.to_be_bytes());

        let mut out = Vec::new();
        out.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&52u16.to_be_bytes());
        out.extend_from_slice(&((cp.entries.len() + 1) as u16).to_be_bytes());
        for entry in cp.entries {
            out.extend_from_slice(&entry);
        }
        out.extend_from_slice(&0x0021u16.to_be_bytes());
        out.extend_from_slice(&this_cls.to_be_bytes());
        out.extend_from_slice(&super_cls.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());

        // fields: 2 for FlakyTask (counter + volatile hits), 1 final for CleanHelper
        if include_flaky_patterns {
            out.extend_from_slice(&2u16.to_be_bytes());
            out.extend_from_slice(&0x0001u16.to_be_bytes());
            out.extend_from_slice(&field_name.to_be_bytes());
            out.extend_from_slice(&field_desc.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&0x0041u16.to_be_bytes()); // ACC_PUBLIC | ACC_VOLATILE
            out.extend_from_slice(&vol_field_name.to_be_bytes());
            out.extend_from_slice(&vol_field_desc.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
        } else {
            out.extend_from_slice(&1u16.to_be_bytes());
            out.extend_from_slice(&0x0011u16.to_be_bytes()); // ACC_PUBLIC | ACC_FINAL
            out.extend_from_slice(&field_name.to_be_bytes());
            out.extend_from_slice(&field_desc.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
        }

        if include_flaky_patterns {
            out.extend_from_slice(&2u16.to_be_bytes());
            out.extend_from_slice(&0x0021u16.to_be_bytes()); // ACC_PUBLIC | ACC_SYNCHRONIZED
            out.extend_from_slice(&run_name.to_be_bytes());
            out.extend_from_slice(&run_desc.to_be_bytes());
            out.extend_from_slice(&2u16.to_be_bytes());
            out.extend_from_slice(&code_attr);
            out.extend_from_slice(&rva_attr);

            out.extend_from_slice(&0x0001u16.to_be_bytes()); // ACC_PUBLIC
            out.extend_from_slice(&bump_name.to_be_bytes());
            out.extend_from_slice(&bump_desc.to_be_bytes());
            out.extend_from_slice(&1u16.to_be_bytes());
            out.extend_from_slice(&bump_code_attr);
        } else {
            out.extend_from_slice(&1u16.to_be_bytes());
            out.extend_from_slice(&0x0001u16.to_be_bytes()); // ACC_PUBLIC
            out.extend_from_slice(&run_name.to_be_bytes());
            out.extend_from_slice(&run_desc.to_be_bytes());
            out.extend_from_slice(&1u16.to_be_bytes());
            out.extend_from_slice(&code_attr);
        }

        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&source_file_attr_name.to_be_bytes());
        out.extend_from_slice(&2u32.to_be_bytes());
        out.extend_from_slice(&source_file_val.to_be_bytes());
        out
    }

    #[test]
    fn handle_audit_bytecode_scans_classes_writes_summary_and_returns_exit_code() {
        let dir = TempDir::new();
        let clean_cp = dir.path().join("clean/com/example");
        let flaky_cp = dir.path().join("flaky/com/example");
        std::fs::create_dir_all(&clean_cp).unwrap();
        std::fs::create_dir_all(&flaky_cp).unwrap();
        std::fs::write(
            clean_cp.join("CleanHelper.class"),
            build_synthetic_test_class(false),
        )
        .unwrap();
        std::fs::write(
            flaky_cp.join("FlakyTask.class"),
            build_synthetic_test_class(true),
        )
        .unwrap();

        // Missing classpath & project_dir fails cleanly.
        let empty_args = AuditBytecodeArgs::default();
        assert!(handle_audit_bytecode(&empty_args).is_err());

        // Clean class returns exit code 0 and writes summary.
        let summary_path = dir.path().join("out/class-summary-v1.bin");
        let clean_args = AuditBytecodeArgs {
            classpath: vec![dir.path().join("clean")],
            project_dir: None,
            gradle: false,
            write_summary: Some(summary_path.clone()),
            java_release: None,
            json: true,
        };
        assert_eq!(handle_audit_bytecode(&clean_args).unwrap(), 0);
        assert!(summary_path.is_file());

        // FlakyTask with --gradle detects findings and returns exit code 1.
        let flaky_args = AuditBytecodeArgs {
            classpath: vec![dir.path().join("flaky")],
            project_dir: None,
            gradle: true,
            write_summary: None,
            java_release: None,
            json: false,
        };
        assert_eq!(handle_audit_bytecode(&flaky_args).unwrap(), 1);
    }

    #[test]
    fn handle_audit_bytecode_rejects_missing_empty_inputs_and_flags_incomplete() {
        let dir = TempDir::new();
        let pkg = dir.path().join("cp/com/example");
        std::fs::create_dir_all(&pkg).unwrap();
        let flaky_file = pkg.join("FlakyTask.class");
        std::fs::write(&flaky_file, build_synthetic_test_class(true)).unwrap();
        let args = |cp: Vec<PathBuf>| AuditBytecodeArgs {
            classpath: cp,
            gradle: true,
            json: true,
            ..AuditBytecodeArgs::default()
        };

        // A single .class file is analysed exactly like its directory.
        assert_eq!(handle_audit_bytecode(&args(vec![flaky_file.clone()])).unwrap(), 1);
        let single = rewind_core::classfile::audit_classpath(&[flaky_file], true, None, None)
            .unwrap();
        let whole =
            rewind_core::classfile::audit_classpath(&[dir.path().join("cp")], true, None, None)
                .unwrap();
        assert_eq!(single.concurrency_findings, whole.concurrency_findings);
        assert!(!single.concurrency_findings.is_empty());

        // Missing path, empty directory, and empty --project-dir are errors, not exit 0.
        let missing = dir.path().join("nonexistent/classes");
        let err = handle_audit_bytecode(&args(vec![missing.clone()])).unwrap_err();
        assert!(err.to_string().contains(&missing.display().to_string()));
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let err = handle_audit_bytecode(&args(vec![empty.clone()])).unwrap_err();
        assert!(err.to_string().contains("no classes analysed"), "{err}");
        let err = handle_audit_bytecode(&AuditBytecodeArgs {
            project_dir: Some(empty),
            ..AuditBytecodeArgs::default()
        })
        .unwrap_err();
        assert!(err.to_string().contains("build the project first"), "{err}");

        // A clean class plus an unparsable one: incomplete, distinct exit code.
        let mixed = dir.path().join("mixed/com/example");
        std::fs::create_dir_all(&mixed).unwrap();
        std::fs::write(mixed.join("CleanHelper.class"), build_synthetic_test_class(false))
            .unwrap();
        std::fs::write(mixed.join("Broken.class"), b"garbage").unwrap();
        let mixed_args = AuditBytecodeArgs {
            classpath: vec![dir.path().join("mixed")],
            ..AuditBytecodeArgs::default()
        };
        assert_eq!(
            handle_audit_bytecode(&mixed_args).unwrap(),
            AUDIT_BYTECODE_EXIT_INCOMPLETE
        );
        assert_eq!(audit_bytecode_exit_code(2, true), 1);
        assert_eq!(audit_bytecode_exit_code(0, false), 0);
    }

    #[test]
    fn audit_bytecode_output_surfaces_analysis_notes_in_text_and_json() {
        let report = rewind_core::classfile::BytecodeAuditReport {
            classes_scanned: 1,
            classpath_sha256: "sha256:00".to_string(),
            summary_methods: 0,
            effectively_final_fields: 0,
            summary_written_to: None,
            concurrency_findings: Vec::new(),
            gradle_report: None,
            parse_failures: Vec::new(),
            analysis_notes: vec!["lock-order analysis budget exhausted".to_string()],
            incomplete: true,
        };
        let mut text = Vec::new();
        write_audit_bytecode_output(&report, false, &mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(
            text.contains("incomplete: analysis note: lock-order analysis budget exhausted"),
            "{text}"
        );
        assert!(!text.contains("could not be parsed"), "{text}");

        let mut json = Vec::new();
        write_audit_bytecode_output(&report, true, &mut json).unwrap();
        let val: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(val["incomplete"], serde_json::json!(true));
        assert_eq!(
            val["analysisNotes"],
            serde_json::json!(["lock-order analysis budget exhausted"])
        );
    }

    #[test]
    fn handle_slice_crash_audit_refuses_unresolved_frames_and_missing_classpath() {
        let dir = TempDir::new();
        let pkg = dir.path().join("classes/com/example");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("FlakyTask.class"), build_synthetic_test_class(true)).unwrap();
        let trace_path = dir.path().join("crash.txt");
        std::fs::write(
            &trace_path,
            "java.lang.NullPointerException\n\tat com.other.Missing.run(Missing.java:16)\n",
        )
        .unwrap();
        let bci_set_path = dir.path().join("out/target-bci.json");
        let slice = |cp: PathBuf| SliceCrashArgs {
            classpath: vec![cp],
            stack_trace_file: Some(trace_path.clone()),
            stack_trace: None,
            output_bci_set: Some(bci_set_path.clone()),
            json: false,
        };

        let missing = dir.path().join("nonexistent");
        let err = handle_slice_crash(&slice(missing.clone())).unwrap_err().to_string();
        assert!(err.contains(&missing.display().to_string()), "{err}");

        let err = handle_slice_crash(&slice(dir.path().join("classes")))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("none of the 1 stack frame(s) could be found")
                && err.contains("com.other.Missing.run"),
            "{err}"
        );
        assert!(!bci_set_path.exists(), "no target-bci-set may be written");

        // Resolved frames with no breakpoints: no `next:` advice, nothing written.
        let result = rewind_core::classfile::slicer::SliceResult {
            parsed_trace: rewind_core::classfile::slicer::ParsedCrashTrace {
                exception_type: None,
                message: None,
                npe_hint: None,
                assertion_actual: None,
                frames: Vec::new(),
            },
            resolved_frames: Vec::new(),
            target_bci_set: Default::default(),
            summary: "x".to_string(),
        };
        let mut buf = Vec::new();
        write_slice_crash_output(&result, None, false, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(!text.contains("next: rewind check"), "{text}");
        assert!(text.contains("nothing to arm"), "{text}");
    }

    #[test]
    fn handle_slice_crash_and_surgical_check_wire_conflict_sites_into_run_request() {
        use crate::cli::{CliCommand, RewindCli};
        use clap::Parser;

        #[derive(Clone, Debug, Args)]
        struct EmptyExtra {}

        struct SurgicalBackend;
        impl CliBackend for SurgicalBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Jvm,
                    runtime_version: "21".to_string(),
                    target: "com.example.FlakyTaskTest".to_string(),
                    target_kind: "junit".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:surgical".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.try_resolved_perturbations()?,
                    adapter: Box::new(EchoConfigAdapter),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(EchoConfigAdapter),
                    "junit".to_string(),
                    "line".to_string(),
                ))
            }
        }

        let dir = TempDir::new();
        let classes_root = dir.path().join("classes");
        let pkg_dir = classes_root.join("com/example");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("FlakyTask.class"),
            build_synthetic_test_class(true),
        )
        .unwrap();

        let trace_path = dir.path().join("crash.txt");
        std::fs::write(
            &trace_path,
            "java.lang.NullPointerException: Cannot invoke \"String.length()\" because \"this.counter\" is null\n\tat com.example.FlakyTask.run(FlakyTask.java:16)\n",
        )
        .unwrap();
        let bci_set_path = dir.path().join("out/target-bci.json");

        let slice_args = SliceCrashArgs {
            classpath: vec![classes_root],
            stack_trace_file: Some(trace_path),
            stack_trace: None,
            output_bci_set: Some(bci_set_path.clone()),
            json: true,
        };
        assert_eq!(handle_slice_crash(&slice_args).unwrap(), 0);
        assert!(bci_set_path.is_file());

        let parsed_bci_set = rewind_core::classfile::slicer::TargetBciSet::from_path_or_json(
            bci_set_path.to_str().unwrap(),
        )
        .unwrap();
        let expected_sites = parsed_bci_set.to_conflict_sites();
        assert!(
            !expected_sites.is_empty(),
            "expected non-empty conflict_sites from sliced crash trace"
        );

        let store_path = dir.path().join("runs");
        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "check",
            "--seeds",
            "1",
            "--jobs",
            "1",
            "--no-cache",
            "--no-analyze",
            "--store",
            store_path.to_str().unwrap(),
            "--strategy",
            "surgical",
            "--target-bci-set",
            bci_set_path.to_str().unwrap(),
            "--",
            "com.example.FlakyTaskTest",
        ])
        .unwrap();
        let check_args = match cli.command {
            CliCommand::Check(c) => c,
            _ => panic!("expected check"),
        };

        let backend = SurgicalBackend;
        let outcome = execute_check_with_backend(&check_args, &backend).unwrap();
        assert_eq!(outcome.batch.records.len(), 1);
        let rec = &outcome.batch.records[0];
        // The strategy that ran is what the record, its JSON (as emitted by `check --json`) and
        // run.json say: surgical, never a silent `conflict` alias.
        assert_eq!(rec.strategy.to_string(), "surgical");
        assert_eq!(serde_json::to_value(rec).unwrap()["strategy"], "surgical");

        let store = RunStore::new(store_path);
        let (_, run_dir) = store.resolve_run(&rec.run_id).unwrap();
        let run_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(run_dir.join("run.json")).unwrap())
                .unwrap();
        assert_eq!(run_json["strategy"], "surgical");
        let captured_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
        )
        .unwrap();
        // The worker config names `surgical`, which `RewindScheduler.Strategy.parse` maps to
        // SURGICAL and rewindpy's protocol accepts.
        assert_eq!(captured_cfg["strategy"], "surgical");
        assert_eq!(
            captured_cfg["conflictSites"],
            serde_json::json!(expected_sites)
        );
    }

    #[test]
    fn check_rejects_perturbations_the_runtime_does_not_implement_before_running() {
        use crate::cli::{CliCommand, RewindCli};
        use clap::Parser;

        #[derive(Clone, Debug, Args)]
        struct EmptyExtra {}

        struct JvmMock;
        impl CliBackend for JvmMock {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }
            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Jvm,
                    runtime_version: "17".to_string(),
                    target: "T#t".to_string(),
                    target_kind: "junit".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:test".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.perturbations.to_config(),
                    adapter: Box::new(EchoConfigAdapter),
                })
            }
            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        for flag in ["--cancel-chaos", "--fs-chaos", "--net-replay", "--propagate-children"] {
            let cli = RewindCli::<EmptyExtra>::try_parse_from([
                "rewindjvm",
                "check",
                "--seeds",
                "2",
                "--store",
                store_path.to_str().unwrap(),
                flag,
                "--",
                "T#t",
            ])
            .unwrap();
            let CliCommand::Check(args) = cli.command else {
                panic!("expected check");
            };
            let err = execute_check_with_backend(&args, &JvmMock)
                .err()
                .expect("unsupported flag must be rejected")
                .to_string();
            assert!(
                err.starts_with(&format!("{flag} is not implemented for the jvm runtime")),
                "{err}"
            );
        }
        assert!(!store_path.exists(), "no run may start for a rejected flag");
    }

    #[test]
    fn check_strategy_rejects_unimplemented_aliases_and_surgical_without_targets() {
        use crate::cli::{CliCommand, RewindCli};
        use clap::Parser;

        #[derive(Clone, Debug, Args)]
        struct EmptyExtra {}

        struct NeverBackend;
        impl CliBackend for NeverBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }
            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Jvm,
                    runtime_version: "17".to_string(),
                    target: "T#t".to_string(),
                    target_kind: "junit".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:test".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.perturbations.to_config(),
                    adapter: Box::new(EchoConfigAdapter),
                })
            }
            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        for (strategy, expected) in [
            ("trust", "TruSt DPOR is not implemented by any worker"),
            ("trust", "--strategy exhaustive"),
            ("pos", "Partial Order Sampling is not implemented by the workers yet"),
            ("pos", "previously ran `conflict`"),
            ("surgical", "--strategy surgical requires --target-bci-set"),
        ] {
            let cli = RewindCli::<EmptyExtra>::try_parse_from([
                "rewindjvm",
                "check",
                "--seeds",
                "2",
                "--store",
                store_path.to_str().unwrap(),
                "--strategy",
                strategy,
                "--",
                "T#t",
            ])
            .unwrap();
            let CliCommand::Check(args) = cli.command else {
                panic!("expected check");
            };
            let err = execute_check_with_backend(&args, &NeverBackend)
                .err()
                .unwrap_or_else(|| panic!("--strategy {strategy} must be rejected"))
                .to_string();
            assert!(err.contains(expected), "{strategy}: {err}");
        }
        assert!(!store_path.exists(), "no run may start for a rejected strategy");
    }

    #[test]
    fn replay_and_fork_restore_recorded_launch_policy_and_report_inputs_drift() {
        use rewind_core::runner::WorkerCommand;
        use rewind_core::schema::RunCalibration;
        use std::sync::{Arc, Mutex};

        struct CapturingAdapter {
            captured: Arc<Mutex<Vec<RunRequest>>>,
        }

        impl WorkerAdapter for CapturingAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.captured.lock().unwrap().push(req.clone());
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cp "$cfg" "$run_dir/captured_config.json"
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
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct DriftedBackend {
            captured: Arc<Mutex<Vec<RunRequest>>>,
        }

        impl CliBackend for DriftedBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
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
                unreachable!()
            }

            fn resolve_for_existing_detailed(
                &self,
                _record: &RunRecord,
            ) -> Result<ExistingRunContext> {
                Ok(ExistingRunContext {
                    adapter: Box::new(CapturingAdapter {
                        captured: Arc::clone(&self.captured),
                    }),
                    target_kind: "junit".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: Some("sha256:changed".to_string()),
                    runtime_version: None,
                })
            }
        }

        let dir = TempDir::new();
        let store = RunStore::new(dir.path().join("runs"));
        let (parent_id, parent_dir) = store.allocate_run_dir("parentpolicy").unwrap();

        let mut parent = make_test_run_record(&parent_id, 11, RunStatus::Pass, 5, "sha256:ev");
        parent.inputs_hash = "sha256:parent".to_string();
        parent.virtual_cpus = 2;
        parent.timezone = "America/New_York".to_string();
        parent.locale = "en_US.UTF-8".to_string();
        parent.perturbations.calibration = RunCalibration {
            pct_horizon: Some(12),
            first_concurrent_step: Some(1),
            last_concurrent_step: Some(10),
            ..RunCalibration::default()
        };
        store.write_run_record(&parent_dir, &parent).unwrap();
        std::fs::write(
            parent_dir.join("events.jsonl"),
            "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n",
        )
        .unwrap();

        let parent_wc = serde_json::json!({
            "runId": parent_id,
            "runDir": parent_dir.to_string_lossy(),
            "mode": "run",
            "strategy": "pct",
            "seed": 11,
            "depth": 3,
            "maxSteps": 100,
            "timeoutVirtualNs": 1_000_000,
            "forkFromStep": null,
            "parentSchedulePath": null,
            "parentEventsPath": null,
            "target": "SampleTest",
            "targetKind": "junit",
            "preemptOn": "line",
            "debug": false,
            "unmanagedBlockMs": 2000,
            "portIsolation": true,
            "portRangeStart": 21000,
            "portRangeEnd": 21063,
            "conflictSites": ["App.java:12", "App.java:24"],
            "pctHorizon": 50,
            "firstConcurrentStep": 4,
            "lastConcurrentStep": 80
        });
        std::fs::write(
            parent_dir.join(".worker_config.json"),
            serde_json::to_string_pretty(&parent_wc).unwrap(),
        )
        .unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let backend = DriftedBackend {
            captured: Arc::clone(&captured),
        };

        let replay_args = ReplayArgs {
            run_id: parent_id.clone(),
            store: Some(store.root().to_path_buf()),
            debug: false,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            json: true,
        };
        let replay_outcome = execute_replay_with_backend(
            &replay_args,
            &backend,
            &store,
            &parent,
            parent_dir.clone(),
        )
        .unwrap();

        let fork_args = ForkArgs {
            run_id: parent_id,
            step_pos: Some(0),
            from_flag: None,
            seed: Some(12),
            strategy: None,
            depth: None,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            debug: false,
            snapshot: SnapshotCliArgs::default(),
            store: Some(store.root().to_path_buf()),
            json: true,
        };
        let fork_outcome = execute_fork_with_backend(
            &fork_args,
            &backend,
            &store,
            &parent,
            parent_dir,
            0,
        )
        .unwrap();

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        for req in reqs.iter() {
            assert!(req.port_isolation);
            assert_eq!(req.port_range_base, Some(21000));
            assert_eq!(req.port_range_size, Some(64));
            assert_eq!(
                req.conflict_sites,
                vec!["App.java:12".to_string(), "App.java:24".to_string()]
            );
            assert_eq!(req.pct_horizon, Some(50));
            assert_eq!(req.first_concurrent_step, Some(4));
            assert_eq!(req.last_concurrent_step, Some(80));
            assert_eq!(req.inputs_hash, "sha256:changed");
            assert_eq!(req.virtual_cpus, 2);
            assert_eq!(req.timezone, "America/New_York");
            assert_eq!(req.locale, "en_US.UTF-8");
        }

        let expected_drift = InputsDrift {
            parent_inputs_hash: "sha256:parent".to_string(),
            current_inputs_hash: "sha256:changed".to_string(),
        };
        assert_eq!(replay_outcome.inputs_drift.as_ref(), Some(&expected_drift));
        assert_eq!(fork_outcome.inputs_drift.as_ref(), Some(&expected_drift));

        let mut replay_json_buf = Vec::new();
        write_replay_output(
            &replay_outcome.parent_run_id,
            replay_outcome.parent_replayable,
            &replay_outcome.run,
            replay_outcome.identical,
            replay_outcome.inputs_drift.as_ref(),
            true,
            &mut replay_json_buf,
        )
        .unwrap();
        let replay_json: serde_json::Value = serde_json::from_slice(&replay_json_buf).unwrap();
        assert_eq!(replay_json["inputsDrift"]["parentInputsHash"], "sha256:parent");
        assert_eq!(replay_json["inputsDrift"]["currentInputsHash"], "sha256:changed");
        assert!(replay_json["run"].get("command").is_none());

        let mut fork_json_buf = Vec::new();
        write_fork_output(
            &fork_outcome.parent_run_id,
            fork_outcome.from_step,
            &fork_outcome.run,
            fork_outcome.inputs_drift.as_ref(),
            true,
            &mut fork_json_buf,
        )
        .unwrap();
        let fork_json: serde_json::Value = serde_json::from_slice(&fork_json_buf).unwrap();
        assert_eq!(fork_json["inputsDrift"]["parentInputsHash"], "sha256:parent");
        assert_eq!(fork_json["inputsDrift"]["currentInputsHash"], "sha256:changed");
        assert!(fork_json.get("command").is_none());
    }

    #[test]
    fn python_target_bci_set_accepted_by_shared_check_and_invalid_rejected() {
        use crate::cli::{CliCommand, RewindCli};
        use clap::Parser;

        #[derive(Clone, Debug, Args)]
        struct EmptyExtra {}

        struct PySurgicalBackend;
        impl CliBackend for PySurgicalBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }
            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Python,
                    runtime_version: "3.13.2".to_string(),
                    target: "tests/test_race.py::test_counter".to_string(),
                    target_kind: "pytest".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:py".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.perturbations.to_config(),
                    adapter: Box::new(EchoConfigAdapter),
                })
            }
            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--seeds",
            "1",
            "--jobs",
            "1",
            "--no-cache",
            "--no-analyze",
            "--store",
            store_path.to_str().unwrap(),
            "--strategy",
            "surgical",
            "--target-bci-set",
            "foo.py:12@4,bar.py:20,foo.py:12@4",
            "--",
            "tests/test_race.py::test_counter",
        ])
        .unwrap();
        let CliCommand::Check(args) = cli.command else {
            panic!("expected check");
        };
        let outcome = execute_check_with_backend(&args, &PySurgicalBackend).unwrap();
        assert_eq!(outcome.batch.records.len(), 1);
        let store = RunStore::new(store_path.clone());
        let (_, run_dir) = store.resolve_run(&outcome.batch.records[0].run_id).unwrap();
        let captured_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(run_dir.join("captured_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(captured_cfg["strategy"], "surgical");
        assert_eq!(
            captured_cfg["conflictSites"],
            serde_json::json!(["foo.py:12@4", "bar.py:20"])
        );

        // Invalid Python --target-bci-set specs produce a clear Python syntax error.
        let bad_cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindpy",
            "check",
            "--seeds",
            "1",
            "--store",
            store_path.to_str().unwrap(),
            "--strategy",
            "surgical",
            "--target-bci-set",
            "not_valid",
            "--",
            "tests/test_race.py::test_counter",
        ])
        .unwrap();
        let CliCommand::Check(bad_args) = bad_cli.command else {
            panic!("expected check");
        };
        let err = execute_check_with_backend(&bad_args, &PySurgicalBackend)
            .err()
            .expect("invalid Python surgical spec must fail")
            .to_string();
        assert!(err.contains("file.py:line"), "unexpected error: {err}");

        assert!(validate_python_target_bci_set("").is_err());
        assert!(validate_python_target_bci_set("foo.py:0").is_err());
        assert!(validate_python_target_bci_set("foo.py:12@bad").is_err());
        assert!(validate_python_target_bci_set(":12").is_err());
    }

    #[test]
    fn check_exit_code_for_outcome_exits_2_on_exhaustive_inconclusive_and_prints_reason() {
        let pass_rec = make_test_run_record("expass01", 0, RunStatus::Pass, 10, "sha256:ex");
        let breakdown = OutcomeBreakdown::from_records(std::slice::from_ref(&pass_rec));
        assert_eq!(breakdown.target_pass, 1);
        assert_eq!(breakdown.target_failure, 0);

        let inconclusive_reason =
            "expass01: inconclusive: fairness quota demotion reached before bound";
        let report = ExhaustiveReport {
            max_preemptions: 2,
            max_runs: 256,
            explored: 1,
            pruned_equivalent: 0,
            pruned_equivalent_schedules: 0,
            pruned_preemption_bound: 0,
            exhaustive_proven: false,
            budget_exhausted: false,
            passed: 1,
            failed: 0,
            outcome_breakdown: breakdown.clone(),
            records: vec![pass_rec.clone()],
            retained_passing: vec![pass_rec.clone()],
            failed_runs: vec![],
            coverage_gaps: vec![inconclusive_reason.to_string()],
        };

        assert_eq!(
            check_exit_code_for_outcome(&breakdown, Some(&report)),
            CHECK_EXIT_INCONCLUSIVE
        );
        assert_eq!(CHECK_EXIT_INCONCLUSIVE, 2);

        // Non-inconclusive passing exhaustive run exits 0.
        let clean_report = ExhaustiveReport {
            exhaustive_proven: true,
            coverage_gaps: vec![],
            ..report.clone()
        };
        assert_eq!(check_exit_code_for_outcome(&breakdown, Some(&clean_report)), 0);

        // Failure still exits 1 even when inconclusive.
        let fail_rec = make_test_run_record("exfail01", 1, RunStatus::Fail, 10, "sha256:exf");
        let fail_breakdown = OutcomeBreakdown::from_records(&[pass_rec.clone(), fail_rec]);
        assert_eq!(
            check_exit_code_for_outcome(&fail_breakdown, Some(&report)),
            1
        );

        let batch = CheckBatchResult {
            records: vec![pass_rec.clone()],
            retained_passing: vec![pass_rec],
            failed_runs: vec![],
        };

        let mut txt = Vec::new();
        write_check_output(
            &batch,
            None,
            Some(&report),
            None,
            None,
            "rewindjvm",
            false,
            &mut txt,
        )
        .unwrap();
        let txt_str = String::from_utf8(txt).unwrap();
        assert!(
            txt_str.contains(&format!("exhaustive inconclusive: {inconclusive_reason}")),
            "{txt_str}"
        );

        let mut json_buf = Vec::new();
        write_check_output(
            &batch,
            None,
            Some(&report),
            None,
            None,
            "rewindjvm",
            true,
            &mut json_buf,
        )
        .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["inconclusiveReason"], inconclusive_reason);
    }

    #[test]
    fn check_json_and_ls_json_strip_command_and_ls_table_aligns_long_ids() {
        use rewind_core::schema::FailureInfo;

        let mut pass_rec = make_test_run_record("abcd1234ef567890-1", 0, RunStatus::Pass, 5, "sha256:p");
        pass_rec.command = vec![
            "java".to_string(),
            "-cp".to_string(),
            "/very/long/classpath.jar".to_string(),
        ];

        let mut failed_runs = Vec::new();
        let mut records = vec![pass_rec.clone()];
        for i in 0..25u64 {
            let mut f = make_test_run_record(
                &format!("failrun{i:02}"),
                i + 1,
                RunStatus::Fail,
                8,
                &format!("sha256:f{i}"),
            );
            f.command = vec!["java".to_string(), "-cp".to_string(), "big.jar".to_string()];
            f.failure = Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "boom".to_string(),
                step: Some(7),
                thread: Some("T0".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            });
            records.push(f.clone());
            failed_runs.push(f);
        }
        let mut he = make_test_run_record("herr0001", 99, RunStatus::HarnessError, 0, "");
        he.command = vec!["java".to_string(), "-cp".to_string(), "big.jar".to_string()];
        records.push(he);

        let ex_report = ExhaustiveReport {
            max_preemptions: 1,
            max_runs: 256,
            explored: 25,
            pruned_equivalent: 0,
            pruned_equivalent_schedules: 0,
            pruned_preemption_bound: 0,
            exhaustive_proven: false,
            budget_exhausted: false,
            passed: 1,
            failed: 25,
            outcome_breakdown: OutcomeBreakdown::from_records(&records),
            records: records.clone(),
            retained_passing: vec![pass_rec.clone()],
            failed_runs: failed_runs.clone(),
            coverage_gaps: vec![],
        };

        let batch = CheckBatchResult {
            records: records.clone(),
            retained_passing: vec![pass_rec.clone()],
            failed_runs: failed_runs.clone(),
        };

        let mut check_json_buf = Vec::new();
        write_check_output(
            &batch,
            None,
            Some(&ex_report),
            None,
            None,
            "rewindjvm",
            true,
            &mut check_json_buf,
        )
        .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&check_json_buf).unwrap();

        assert!(val["firstFailure"].get("command").is_none());
        assert!(val["retainedPassing"][0].get("command").is_none());
        assert_eq!(val["failedRuns"].as_array().unwrap().len(), 20);
        assert_eq!(val["failedRunsTotal"], 25);
        assert_eq!(val["failedRunsTruncated"], true);
        for item in val["failedRuns"].as_array().unwrap() {
            assert!(item.get("command").is_none());
        }
        for item in val["harnessErrorRuns"].as_array().unwrap() {
            assert!(item.get("command").is_none());
        }
        assert_eq!(val["exhaustive"]["records"].as_array().unwrap().len(), 20);
        assert_eq!(val["exhaustive"]["recordsTotal"], 27);
        assert_eq!(val["exhaustive"]["recordsTruncated"], true);
        for item in val["exhaustive"]["records"].as_array().unwrap() {
            assert!(item.get("command").is_none());
        }
        for item in val["exhaustive"]["failedRuns"].as_array().unwrap() {
            assert!(item.get("command").is_none());
        }
        assert_eq!(
            val["next"],
            serde_json::json!(["rewindjvm replay failrun00"])
        );

        let ls_runs = vec![
            pass_rec,
            make_test_run_record("short01", 1, RunStatus::Fail, 3, "sha256:s"),
        ];
        let mut ls_json_buf = Vec::new();
        write_ls_output(&ls_runs, Path::new("/tmp/runs"), true, &mut ls_json_buf).unwrap();
        let ls_val: serde_json::Value = serde_json::from_slice(&ls_json_buf).unwrap();
        for item in ls_val.as_array().unwrap() {
            assert!(item.get("command").is_none());
        }

        let mut ls_txt_buf = Vec::new();
        write_ls_output(&ls_runs, Path::new("/tmp/runs"), false, &mut ls_txt_buf).unwrap();
        let ls_txt = String::from_utf8(ls_txt_buf).unwrap();
        let lines: Vec<&str> = ls_txt.lines().collect();
        assert_eq!(lines.len(), 3);
        let status_col_hdr = lines[0].find("STATUS").unwrap();
        let status_col_long = lines[1].find("pass").unwrap();
        let status_col_short = lines[2].find("fail").unwrap();
        assert_eq!(status_col_hdr, status_col_long);
        assert_eq!(status_col_hdr, status_col_short);
    }

    #[test]
    fn events_rejects_inverted_range_and_missing_passing_events_and_fork_rejects_out_of_bounds_step() {
        let dir = TempDir::new();
        let store = RunStore::new(dir.path().join("runs"));
        let (pass_id, pass_dir) = store.allocate_run_dir("passnoev").unwrap();
        let pass_rec = make_test_run_record(&pass_id, 0, RunStatus::Pass, 5, "sha256:p");
        store.write_run_record(&pass_dir, &pass_rec).unwrap();

        let inverted_args = EventsArgs {
            run_id: pass_id.clone(),
            from: Some(10),
            to: Some(5),
            thread: None,
            kind: None,
            limit: None,
            json: false,
            store: Some(store.root().to_path_buf()),
        };
        let inv_err = handle_events(&inverted_args)
            .err()
            .expect("inverted step range must fail")
            .to_string();
        assert!(inv_err.contains("--from (10) must be <= --to (5)"), "{inv_err}");

        let missing_ev_args = EventsArgs {
            run_id: pass_id.clone(),
            from: None,
            to: None,
            thread: None,
            kind: None,
            limit: None,
            json: false,
            store: Some(store.root().to_path_buf()),
        };
        let missing_err = handle_events(&missing_ev_args)
            .err()
            .expect("missing events.jsonl on pass run must fail")
            .to_string();
        assert!(missing_err.contains("events.jsonl"), "{missing_err}");
        assert!(missing_err.contains("--keep-passing"), "{missing_err}");

        struct UnusedBackend;
        impl CliBackend for UnusedBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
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
                unreachable!()
            }
        }

        let fork_args = ForkArgs {
            run_id: pass_id,
            step_pos: Some(6),
            from_flag: None,
            seed: Some(1),
            strategy: None,
            depth: None,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            debug: false,
            snapshot: SnapshotCliArgs::default(),
            store: Some(store.root().to_path_buf()),
            json: false,
        };
        let fork_err = execute_fork_with_backend(
            &fork_args,
            &UnusedBackend,
            &store,
            &pass_rec,
            pass_dir,
            6,
        )
        .err()
        .expect("out-of-bounds fork step must fail")
        .to_string();
        assert!(
            fork_err.contains("exceeds parent run") && fork_err.contains("total steps (5)"),
            "{fork_err}"
        );
    }

    #[test]
    fn normalize_why_no_repro_report_fixes_python_label_and_preserves_flags() {
        let dir = TempDir::new();
        let venv = dir.path().join(".venv-base");
        let venv_bin = venv.join("bin");
        std::fs::create_dir_all(&venv_bin).unwrap();
        std::fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();

        let store = RunStore::new(dir.path().join("runs"));
        let mut py_rec = make_test_run_record("pyrun01", 0, RunStatus::Pass, 5, "sha256:py");
        py_rec.runtime = RuntimeKind::Python;
        py_rec.runtime_version = "3.13.18".to_string();
        py_rec.target = "tests/test_app.py::test_ok".to_string();
        py_rec.command = vec![
            venv_bin.join("python3").to_string_lossy().into_owned(),
            "-m".to_string(),
            "pytest".to_string(),
        ];

        assert_eq!(
            infer_python_flag_from_records(std::slice::from_ref(&py_rec)),
            Some(("--venv", venv.to_string_lossy().into_owned()))
        );

        let mut bare_rec = py_rec.clone();
        bare_rec.command = vec!["python3".to_string()];
        assert_eq!(infer_python_flag_from_records(&[bare_rec]), None);

        let mut sys_rec = py_rec.clone();
        sys_rec.command = vec!["/usr/bin/python3.13".to_string()];
        assert_eq!(
            infer_python_flag_from_records(&[sys_rec]),
            Some(("--python", "/usr/bin/python3.13".to_string()))
        );

        let breakdown = OutcomeBreakdown::from_records(std::slice::from_ref(&py_rec));
        let mut report = build_why_no_repro_from_batch(
            &store,
            std::slice::from_ref(&py_rec),
            &breakdown,
            &py_rec.target,
            None,
        );
        report.next_commands = vec![
            "rewind check --seeds 200 -- tests/test_app.py::test_ok".to_string(),
            "rewind inspect why-no-repro --target tests/test_app.py::test_ok".to_string(),
            "rewind triage -- tests/test_app.py::test_ok".to_string(),
        ];

        normalize_why_no_repro_report(
            &mut report,
            RuntimeKind::Python,
            Some(Path::new("/tmp/s")),
            Some(2),
            Some(("--venv", ".venv-base")),
        );

        let env_diag = report
            .diagnostics
            .iter()
            .find(|d| d.key == "environment")
            .expect("environment diagnostic");
        assert!(
            env_diag.summary.contains("python=3.13.18"),
            "{}",
            env_diag.summary
        );
        assert!(!env_diag.summary.contains("jdk="), "{}", env_diag.summary);

        assert_eq!(
            report.next_commands[0],
            "rewind check --seeds 200 --runtime python --venv .venv-base --store /tmp/s --jobs 2 -- tests/test_app.py::test_ok"
        );
        assert_eq!(
            report.next_commands[1],
            "rewind inspect why-no-repro --target tests/test_app.py::test_ok --store /tmp/s"
        );
        assert_eq!(
            report.next_commands[2],
            "rewind triage --runtime python --venv .venv-base --store /tmp/s -- tests/test_app.py::test_ok"
        );
    }

    #[test]
    fn events_parses_limit_and_handle_events_truncates_cleanly() {
        use crate::cli::{CliCommand, RewindCli};
        use clap::Parser;
        use std::io::Write as _;

        #[derive(Clone, Debug, Args)]
        struct EmptyExtra {}

        let cli = RewindCli::<EmptyExtra>::try_parse_from([
            "rewindjvm",
            "events",
            "run001",
            "--limit",
            "10",
        ])
        .unwrap();
        let CliCommand::Events(parsed_args) = cli.command else {
            panic!("expected Events subcommand");
        };
        assert_eq!(parsed_args.limit, Some(10));

        let dir = TempDir::new();
        let store = RunStore::new(dir.path().join("runs"));
        let (run_id, run_dir) = store.allocate_run_dir("evlimit").unwrap();
        let rec = make_test_run_record(&run_id, 0, RunStatus::Fail, 15, "sha256:ev");
        store.write_run_record(&run_dir, &rec).unwrap();

        let mut ev_file = std::fs::File::create(run_dir.join("events.jsonl")).unwrap();
        for step in 0..15u64 {
            let ev = CanonicalEvent {
                step,
                t: step * 10,
                tid: "T0".to_string(),
                kind: EventKind::MemRead,
                op: "read".to_string(),
                loc: format!("App.java:{}", step + 1),
                res: "x".to_string(),
                detail: String::new(),
            };
            writeln!(ev_file, "{}", serde_json::to_string(&ev).unwrap()).unwrap();
        }

        let mut json_args = parsed_args;
        json_args.run_id = run_id.clone();
        json_args.json = true;
        json_args.store = Some(store.root().to_path_buf());
        let mut json_buf = Vec::new();
        assert_eq!(handle_events_to(&json_args, &mut json_buf).unwrap(), 0);
        let val: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["events"].as_array().unwrap().len(), 10);
        assert_eq!(val["totalEvents"], 15);
        assert_eq!(val["truncated"], true);

        let mut human_args = json_args.clone();
        human_args.json = false;
        let mut human_buf = Vec::new();
        assert_eq!(handle_events_to(&human_args, &mut human_buf).unwrap(), 0);
        let human = String::from_utf8(human_buf).unwrap();
        assert!(
            human.contains("... (10 of 15 events shown; raise --limit or narrow --from/--to)"),
            "{human}"
        );

        let mut untrunc_args = json_args;
        untrunc_args.limit = Some(20);
        let mut untrunc_buf = Vec::new();
        assert_eq!(handle_events_to(&untrunc_args, &mut untrunc_buf).unwrap(), 0);
        let untrunc_val: serde_json::Value = serde_json::from_slice(&untrunc_buf).unwrap();
        assert_eq!(untrunc_val.as_array().unwrap().len(), 15);
    }

    #[test]
    fn replay_and_fork_json_strip_command() {
        let mut rec = make_test_run_record("run_cmd1", 1, RunStatus::Pass, 5, "sha256:cmd");
        rec.command = vec![
            "java".to_string(),
            "-Ddb.password=secret123".to_string(),
            "-cp".to_string(),
            "app.jar".to_string(),
        ];

        let mut replay_buf = Vec::new();
        write_replay_output("parent01", Some(true), &rec, true, None, true, &mut replay_buf)
            .unwrap();
        let replay_val: serde_json::Value = serde_json::from_slice(&replay_buf).unwrap();
        assert!(replay_val["run"].get("command").is_none());

        let mut fork_buf = Vec::new();
        write_fork_output("parent01", 2, &rec, None, true, &mut fork_buf).unwrap();
        let fork_val: serde_json::Value = serde_json::from_slice(&fork_buf).unwrap();
        assert!(fork_val.get("command").is_none());
    }

    #[test]
    fn execute_check_rejects_port_isolation_on_python_runtime() {
        use crate::cli::{CliGranularity, CliStrategy, PerturbationArgs};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct RejectWorkerAdapter {
            invocations: Arc<AtomicUsize>,
        }
        impl WorkerAdapter for RejectWorkerAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<rewind_core::runner::WorkerCommand> {
                self.invocations.fetch_add(1, Ordering::SeqCst);
                panic!("worker must not be invoked when capability validation fails")
            }
        }

        struct PyPortBackend {
            invocations: Arc<AtomicUsize>,
        }
        impl CliBackend for PyPortBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }
            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Python,
                    runtime_version: "3.12.0".to_string(),
                    target: "tests/test_ports.py::test_bind".to_string(),
                    target_kind: "pytest".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:pyport".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.resolved_perturbations(),
                    adapter: Box::new(RejectWorkerAdapter {
                        invocations: Arc::clone(&self.invocations),
                    }),
                })
            }
            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }

        let dir = TempDir::new();
        let invocations = Arc::new(AtomicUsize::new(0));
        let backend = PyPortBackend {
            invocations: Arc::clone(&invocations),
        };
        let args = CheckArgs {
            seeds: 2,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_preemptions: 2,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Full,
            keep_passing: 1,
            jobs: Some(1),
            debug: false,
            store: Some(dir.path().join("runs")),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: true,
            replay_failures_first: None,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            all_deterministic: false,
            port_isolation: true,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            no_warm_pool: false,
            perturbations: PerturbationArgs::default(),
            target: vec!["tests/test_ports.py::test_bind".to_string()],
        };

        let err = execute_check_with_backend(&args, &backend)
            .err()
            .expect("--port-isolation on Python must fail fast")
            .to_string();
        assert!(err.contains("--port-isolation"), "{err}");
        assert!(err.contains("python"), "{err}");
        assert_eq!(invocations.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[test]
    fn execute_check_keep_passing_retains_passing_baseline_with_events_when_first_seed_fails() {
        use crate::cli::{CliGranularity, CliStrategy, PerturbationArgs};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct Seed0FailThenPassFastAdapter {
            invocations: Arc<AtomicUsize>,
        }
        impl WorkerAdapter for Seed0FailThenPassFastAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<rewind_core::runner::WorkerCommand> {
                self.invocations.fetch_add(1, Ordering::SeqCst);
                let is_fail = req.seed == 0;
                let write_events = is_fail || !req.pass_fast;
                let script = if is_fail {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":1,"tid":"T0","kind":"MEM_READ","op":"read","loc":"App.java:10","res":"x","detail":""}
{"step":2,"t":2,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":"fail"}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":2,"virtualTimeNs":2,"failure":{"kind":"assertion","message":"boom","step":2,"thread":"T0","location":null,"deadlock":null,"divergence":null},"targetReached":true,"targetEntry":true,"validCompletion":false}
EOF
"#
                } else if write_events {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":1,"tid":"T0","kind":"MEM_READ","op":"read","loc":"App.java:10","res":"x","detail":""}
{"step":2,"t":2,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":"ok"}
EOF
printf 'RWSCHED-fake' > "$run_dir/schedule.bin"
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":2,"failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}
EOF
"#
                } else {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":2,"eventCount":3,"eventHash":"sha256:0000000000000000000000000000000000000000000000000000000000000000","failure":null,"targetReached":true,"targetEntry":true,"validCompletion":true}
EOF
"#
                };
                Ok(rewind_core::runner::WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct KeepPassingBackend {
            invocations: Arc<AtomicUsize>,
        }
        impl CliBackend for KeepPassingBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }
            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Jvm,
                    runtime_version: "21".to_string(),
                    target: "com.acme.RaceTest".to_string(),
                    target_kind: "junit".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:kp".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.resolved_perturbations(),
                    adapter: Box::new(Seed0FailThenPassFastAdapter {
                        invocations: Arc::clone(&self.invocations),
                    }),
                })
            }
            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        let store = RunStore::new(store_path.clone());
        let invocations = Arc::new(AtomicUsize::new(0));
        let backend = KeepPassingBackend {
            invocations: Arc::clone(&invocations),
        };
        let args = CheckArgs {
            seeds: 2,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_preemptions: 2,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Full,
            keep_passing: 1,
            jobs: Some(1),
            debug: false,
            store: Some(store_path),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: true,
            replay_failures_first: None,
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
            target: vec!["com.acme.RaceTest".to_string()],
        };

        let outcome = execute_check_with_backend(&args, &backend).unwrap();
        assert_eq!(outcome.batch.failed_runs.len(), 1);
        assert_eq!(outcome.batch.retained_passing.len(), 1);
        let pass_rec = &outcome.batch.retained_passing[0];
        assert_eq!(classify_outcome(pass_rec), OutcomeClass::TargetPass);
        let (_, pass_dir) = store.resolve_run(&pass_rec.run_id).unwrap();
        let ev_path = pass_dir.join("events.jsonl");
        assert!(ev_path.is_file(), "retained passing run must have events.jsonl on disk");
        assert!(std::fs::metadata(&ev_path).unwrap().len() > 0);
        // Seed 0 fail + seed 1 pass_fast + seed 1 baseline rerun with pass_fast=false.
        assert_eq!(invocations.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn carbon_i16_i18_standalone_error_propagation_and_unshare_flag_inference() {
        use std::ffi::OsStr;

        // 1. Standalone replay / events propagate store lookup errors so run_cli --json emits JSON error.
        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        std::fs::create_dir_all(&store_path).unwrap();

        let replay_args = ReplayArgs {
            run_id: "missing1234".to_string(),
            store: Some(store_path.clone()),
            debug: false,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            json: true,
        };
        let events_args = EventsArgs {
            run_id: "missing1234".to_string(),
            from: None,
            to: None,
            thread: None,
            kind: None,
            limit: None,
            json: true,
            store: Some(store_path.clone()),
        };

        struct DummyBackend;
        impl CliBackend for DummyBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }
            fn resolve_for_check(&self, _: &CheckArgs, _: u64) -> Result<ResolvedRunContext> {
                unreachable!()
            }
            fn resolve_for_existing(
                &self,
                _: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }
        assert!(handle_replay(&replay_args, &DummyBackend).is_err());
        let mut sink = Vec::new();
        assert!(handle_events_to(&events_args, &mut sink).is_err());

        // 2. infer_python_flag_from_records unwraps `unshare -rn sh -c ... _` netns wrappers.
        let venv = dir.path().join(".venv");
        std::fs::create_dir_all(venv.join("bin")).unwrap();
        std::fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        let py_exe = venv.join("bin/python3");
        std::fs::write(&py_exe, b"").unwrap();
        let mut rec = make_test_run_record("py_netns", 0, RunStatus::Fail, 1, "sha256:x");
        rec.runtime = RuntimeKind::Python;
        rec.command = vec![
            "unshare".into(),
            "-rn".into(),
            "sh".into(),
            "-c".into(),
            "exec \"$@\"".into(),
            "_".into(),
            py_exe.to_string_lossy().into_owned(),
            "-m".into(),
            "rewindpy.worker".into(),
        ];
        assert_eq!(
            infer_python_flag_from_records(&[rec]),
            Some(("--venv", venv.to_string_lossy().into_owned()))
        );
        let _ = OsStr::new("");
    }

    #[test]
    fn fork_exit_code_requires_target_pass_and_rejects_out_of_bounds_on_zero_steps() {
        let mut pass_rec = make_test_run_record("fpass", 0, RunStatus::Pass, 0, "sha256:fp");
        assert_eq!(fork_exit_code(&pass_rec), 0);

        let mut not_reached = pass_rec.clone();
        not_reached.target_reached = Some(false);
        assert_ne!(fork_exit_code(&not_reached), 0);

        let mut target_entry_false = pass_rec.clone();
        target_entry_false.target_entry = Some(false);
        assert_ne!(fork_exit_code(&target_entry_false), 0);

        let mut invalid_completion = pass_rec.clone();
        invalid_completion.valid_completion = Some(false);
        assert_ne!(fork_exit_code(&invalid_completion), 0);

        let mut div_rec = pass_rec.clone();
        div_rec.status = RunStatus::Divergence;
        assert_eq!(fork_exit_code(&div_rec), 2);

        let mut fail_rec = pass_rec.clone();
        fail_rec.status = RunStatus::Fail;
        assert_eq!(fork_exit_code(&fail_rec), 1);

        // J-RUST-08: parent.steps == 0 must reject from_step > 0 unconditionally, and only fall
        // back to schedule.bin when legacy run.json lacks "steps".
        let dir = TempDir::new();
        let store = RunStore::new(dir.path().join("runs"));
        let pzero = store.root().join("pzero");
        std::fs::create_dir_all(&pzero).unwrap();
        pass_rec.run_id = "pzero".to_string();
        pass_rec.steps = 0;
        store.write_run_record(&pzero, &pass_rec).unwrap();
        rewind_core::schedule::Schedule::new(
            0,
            vec![
                rewind_core::schedule::ScheduleStep {
                    thread_id: 0,
                    kind: rewind_core::schedule::DecisionKind::Run,
                    clock_advance_ns: None,
                },
                rewind_core::schedule::ScheduleStep {
                    thread_id: 1,
                    kind: rewind_core::schedule::DecisionKind::Run,
                    clock_advance_ns: None,
                },
            ],
        )
        .write_to_file(&pzero.join("schedule.bin"))
        .unwrap();

        struct NeverBackend;
        impl CliBackend for NeverBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }
            fn resolve_for_check(&self, _: &CheckArgs, _: u64) -> Result<ResolvedRunContext> {
                unreachable!()
            }
            fn resolve_for_existing(
                &self,
                _: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }

        let fork_args = ForkArgs {
            run_id: "pzero".to_string(),
            step_pos: Some(1),
            from_flag: None,
            seed: Some(1),
            strategy: None,
            depth: None,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            debug: false,
            snapshot: SnapshotCliArgs::default(),
            store: Some(store.root().to_path_buf()),
            json: false,
        };
        let err = execute_fork_with_backend(
            &fork_args,
            &NeverBackend,
            &store,
            &pass_rec,
            pzero.clone(),
            1,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(err.contains("total steps (0)"), "{err}");
    }

    #[test]
    fn replay_fork_and_fork_sweep_reconstruct_empty_home_and_empty_path_launch_policy() {
        use clap::Parser;
        use rewind_core::runner::{WorkerCommand, LAUNCH_POLICY_FILENAME};
        use rewind_core::sweep_env::{execute_sweep_env, EnvFactorKind};
        use std::sync::{Arc, Mutex};

        #[derive(Parser)]
        struct WrapForkSweep {
            #[command(flatten)]
            args: ForkSweepArgs,
        }

        struct PolicyCheckingAdapter {
            seen_modes: Arc<Mutex<Vec<(String, String, String)>>>,
        }

        impl WorkerAdapter for PolicyCheckingAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let mode_str = format!("{:?}", req.mode);
                let seen = Arc::clone(&self.seen_modes);
                let _ = &seen;
                let script = format!(
                    r#"
run_dir="$1"
mode="$2"
printf '%s\n' "$mode|HOME=${{HOME-UNSET}}|PATH=${{PATH-UNSET}}" >> "$1/seen_env.txt"
echo '{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}' > "$run_dir/events.jsonl"
echo '{{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"work","loc":"App.java:10","res":"","detail":""}}' >> "$run_dir/events.jsonl"
if [ "${{HOME-UNSET}}" = "" ]; then
  echo '{{"status":"fail","exitCode":1,"steps":2,"virtualTimeNs":10,"failure":{{"kind":"assertion","message":"empty HOME failed","step":2,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
  exit 1
fi
echo '{{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":10,"failure":null}}' > "$run_dir/.worker_result.json"
exit 0
"#
                );
                self.seen_modes.lock().unwrap().push((
                    mode_str.clone(),
                    String::new(),
                    String::new(),
                ));
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script,
                        "sh".to_string(),
                        run_dir.display().to_string(),
                        mode_str,
                    ],
                    env: vec![
                        ("HOME".to_string(), "/tmp/real_home".to_string()),
                        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                    ],
                    cwd: None,
                })
            }
        }

        struct PolicyTestBackend {
            seen_modes: Arc<Mutex<Vec<(String, String, String)>>>,
        }

        impl CliBackend for PolicyTestBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }
            fn resolve_for_check(&self, _: &CheckArgs, _: u64) -> Result<ResolvedRunContext> {
                unreachable!()
            }
            fn resolve_for_existing(
                &self,
                _: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(PolicyCheckingAdapter {
                        seen_modes: Arc::clone(&self.seen_modes),
                    }),
                    "junit".to_string(),
                    "sync".to_string(),
                ))
            }
        }

        let dir = TempDir::new();
        let store = RunStore::new(dir.path().to_path_buf());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "AppTest#testEnv".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 2,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:test".to_string(),
            runtime_version: "21".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "junit".to_string(),
            preempt_on: "sync".to_string(),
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
            wall_timeout_ms: 10_000,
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
        let sweep = execute_sweep_env(
            &store,
            &PolicyCheckingAdapter {
                seen_modes: Arc::clone(&seen),
            },
            &req,
            None,
            true,
        )
        .unwrap();
        let flip = sweep
            .flipping_factors
            .iter()
            .find(|f| f.factor == EnvFactorKind::EmptyHome)
            .unwrap();
        let (orig_rec, orig_dir) = store.read_run_record(&flip.run_id).unwrap();
        rewind_core::schedule::Schedule::new(
            0,
            vec![
                rewind_core::schedule::ScheduleStep {
                    thread_id: 0,
                    kind: rewind_core::schedule::DecisionKind::Run,
                    clock_advance_ns: None,
                },
                rewind_core::schedule::ScheduleStep {
                    thread_id: 0,
                    kind: rewind_core::schedule::DecisionKind::Run,
                    clock_advance_ns: None,
                },
            ],
        )
        .write_to_file(&orig_dir.join("schedule.bin"))
        .unwrap();
        assert!(orig_dir.join(LAUNCH_POLICY_FILENAME).is_file());
        // Even if .worker_config.json is missing, persisted launch_policy.json reconstructs empty_home.
        let _ = std::fs::remove_file(orig_dir.join(".worker_config.json"));
        let loaded = load_recorded_launch_policy(&orig_rec, Some(&orig_dir));
        assert!(loaded.empty_home);

        let backend = PolicyTestBackend {
            seen_modes: Arc::clone(&seen),
        };
        let replay_args = ReplayArgs {
            run_id: orig_rec.run_id.clone(),
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            debug: false,
            store: Some(store.root().to_path_buf()),
            json: false,
        };
        let replay_out =
            execute_replay_with_backend(&replay_args, &backend, &store, &orig_rec, orig_dir.clone())
                .unwrap();
        assert_eq!(replay_out.run.status, RunStatus::Fail);
        let replay_env = std::fs::read_to_string(
            store.root().join(&replay_out.run.run_id).join("seen_env.txt"),
        )
        .unwrap();
        assert!(replay_env.contains("HOME=|"), "replay_env={replay_env}");

        let fork_args = ForkArgs {
            run_id: orig_rec.run_id.clone(),
            step_pos: Some(0),
            from_flag: None,
            seed: Some(5),
            strategy: None,
            depth: None,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            debug: false,
            snapshot: SnapshotCliArgs::default(),
            store: Some(store.root().to_path_buf()),
            json: false,
        };
        let fork_out =
            execute_fork_with_backend(&fork_args, &backend, &store, &orig_rec, orig_dir.clone(), 0)
                .unwrap();
        assert_eq!(fork_out.run.status, RunStatus::Fail);
        let fork_env =
            std::fs::read_to_string(store.root().join(&fork_out.run.run_id).join("seen_env.txt"))
                .unwrap();
        assert!(fork_env.contains("HOME=|"), "fork_env={fork_env}");

        let fork_sweep_args = WrapForkSweep::try_parse_from([
            "fork-sweep",
            &orig_rec.run_id,
            "--from",
            "0",
            "--to",
            "0",
            "--seeds",
            "1",
            "--keep-going",
        ])
        .unwrap()
        .args;
        let sweep_out = execute_fork_sweep_with_backend(
            &fork_sweep_args,
            &backend,
            &store,
            &orig_rec,
            orig_dir,
        )
        .unwrap();
        assert_eq!(sweep_out.result.failed_runs.len(), 1);
        let child_id = &sweep_out.result.failed_runs[0].run_id;
        let child_policy = load_recorded_launch_policy(
            &sweep_out.result.failed_runs[0],
            Some(&store.root().join(child_id)),
        );
        assert!(child_policy.empty_home);
    }

    #[test]
    fn replay_fork_and_fork_sweep_restore_port_isolation_and_unmanaged_block_ms_after_worker_config_deletion() {
        use clap::Parser;
        use rewind_core::runner::{execute_single_run_detailed, WorkerCommand, LAUNCH_POLICY_FILENAME};
        use std::sync::{Arc, Mutex};

        #[derive(Parser)]
        struct WrapForkSweep {
            #[command(flatten)]
            args: ForkSweepArgs,
        }

        struct CapturingAdapter {
            seen: Arc<Mutex<Vec<(bool, Option<u16>, Option<u16>, u64)>>>,
        }

        impl WorkerAdapter for CapturingAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.seen.lock().unwrap().push((
                    req.port_isolation,
                    req.port_range_base,
                    req.port_range_size,
                    req.unmanaged_block_ms,
                ));
                let script = r#"
run_dir="$1"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
exit 0
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        "sh".to_string(),
                        run_dir.display().to_string(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct CapturingBackend {
            seen: Arc<Mutex<Vec<(bool, Option<u16>, Option<u16>, u64)>>>,
        }

        impl CliBackend for CapturingBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }
            fn resolve_for_check(&self, _: &CheckArgs, _: u64) -> Result<ResolvedRunContext> {
                unreachable!()
            }
            fn resolve_for_existing(
                &self,
                _: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(CapturingAdapter {
                        seen: Arc::clone(&self.seen),
                    }),
                    "junit".to_string(),
                    "line".to_string(),
                ))
            }
        }

        let dir = TempDir::new();
        let store = RunStore::new(dir.path().join("runs"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "AppTest#testNet".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 2,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000,
            debug: false,
            inputs_hash: "sha256:net".to_string(),
            runtime_version: "21".to_string(),
            unmanaged_block_ms: 4321,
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
            wall_timeout_ms: 10_000,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: true,
            port_range_base: Some(25_200),
            port_range_size: Some(32),
            netns: false,
            snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };
        let cold = execute_single_run_detailed(
            &store,
            &CapturingAdapter {
                seen: Arc::clone(&seen),
            },
            &req,
        )
        .unwrap();
        let parent_dir = store.root().join(&cold.record.run_id);
        assert!(!parent_dir.join(".worker_config.json").exists());
        assert!(parent_dir.join(LAUNCH_POLICY_FILENAME).is_file());
        rewind_core::schedule::Schedule::new(0, Vec::new())
            .write_to_file(&parent_dir.join("schedule.bin"))
            .unwrap();

        let backend = CapturingBackend {
            seen: Arc::clone(&seen),
        };
        seen.lock().unwrap().clear();

        let replay_args = ReplayArgs {
            run_id: cold.record.run_id.clone(),
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            debug: false,
            store: Some(store.root().to_path_buf()),
            json: false,
        };
        execute_replay_with_backend(
            &replay_args,
            &backend,
            &store,
            &cold.record,
            parent_dir.clone(),
        )
        .unwrap();

        let fork_args = ForkArgs {
            run_id: cold.record.run_id.clone(),
            step_pos: Some(0),
            from_flag: None,
            seed: Some(1),
            strategy: None,
            depth: None,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            debug: false,
            snapshot: SnapshotCliArgs::default(),
            store: Some(store.root().to_path_buf()),
            json: false,
        };
        execute_fork_with_backend(
            &fork_args,
            &backend,
            &store,
            &cold.record,
            parent_dir.clone(),
            0,
        )
        .unwrap();

        let sweep_args = WrapForkSweep::try_parse_from([
            "fork-sweep",
            &cold.record.run_id,
            "--from",
            "0",
            "--to",
            "0",
            "--seeds",
            "1",
            "--keep-passing",
        ])
        .unwrap()
        .args;
        execute_fork_sweep_with_backend(&sweep_args, &backend, &store, &cold.record, parent_dir)
            .unwrap();

        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        for &(port_iso, base, size, unblock_ms) in recorded.iter() {
            assert!(port_iso);
            assert_eq!(base, Some(25_200));
            assert_eq!(size, Some(32));
            assert_eq!(unblock_ms, 4321);
        }
    }
}
