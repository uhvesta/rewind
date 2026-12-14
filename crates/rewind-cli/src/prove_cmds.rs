//! Counterfactual causal proof (`rewind prove`, `rewind prove build`) CLI handlers.

use crate::commands::RuntimeChoice;
use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg, store_flag};
use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use rewind_cli_common::cli::{CliUnmanagedPolicy, SnapshotCliArgs};
use rewind_cli_common::commands::{
    detect_inputs_drift, flush_ignoring_broken_pipe, load_recorded_launch_policy,
    strip_netns_command_wrapper, write_line_ignoring_broken_pipe, CliBackend, ExistingRunContext,
};
use rewind_core::analysis::recommended_verify_seeds;
use rewind_core::bisect_tasks::PreservedFileGuard;
use rewind_core::fault_spec::parse_fault_spec_args;
use rewind_core::prove::{
    prove_auto, prove_build_causation, prove_env_causation, prove_perturbation_causation,
    prove_schedule_causation, validate_stored_record_against_proof, verify_proof,
    verify_proof_with_template, CausalProof, ProofReplayConfig, ProofVerdict, ProveBuildConfig,
    ProveConfig, StoredRecordRole,
};
use rewind_core::runner::{
    wall_timeout_ms_from_env, RunMode, RunRequest, WorkerAdapter, WorkerCommand,
};
#[cfg(test)]
use rewind_core::schema::PerturbationConfig;
use rewind_core::schema::{
    OutcomeBreakdown, RunRecord, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
    DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::{
    candidate_store_dirs, env_store_dir, resolve_store_dir, resolve_store_for_run, RunStore,
};
use rewindjvm_cli::{JvmBackend, JvmCliExtra};
use rewindpy_cli::{PythonBackend, PythonCliExtra};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Proof strategy mode for `rewind prove`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum ProveModeArg {
    /// Automatically choose perturbation -> env/input -> schedule causation.
    #[default]
    Auto,
    /// Prove counterfactual single-step schedule causation (`PROVEN_CAUSAL`).
    Schedule,
    /// Prove counterfactual single-perturbation causation (`PROVEN_PERTURBATION_CAUSAL`).
    Perturbation,
    /// Prove counterfactual environment/input causation (`PROVEN_INPUT_CAUSAL`).
    Env,
}

/// Keep preemption optional so an omitted flag preserves the recorded policy.
#[derive(Clone, Debug, Args)]
pub struct ProvePythonArgs {
    /// Path to Python interpreter executable.
    #[arg(long, value_name = "PATH")]
    python: Option<PathBuf>,
    /// Path to Python virtual environment directory.
    #[arg(long, value_name = "PATH")]
    venv: Option<PathBuf>,
    /// Python test runner selection (`auto`, `pytest`, `unittest`, or `script`).
    #[arg(long, value_enum, default_value_t = rewindpy_cli::project::RunnerMode::Auto)]
    runner: rewindpy_cli::project::RunnerMode,
    /// Preemption granularity for Python runs (`shared-op`, `line`, or `instruction`).
    #[arg(long, value_enum)]
    preempt_on: Option<rewindpy_cli::project::PreemptOn>,
}

impl ProvePythonArgs {
    fn extra(&self) -> PythonCliExtra {
        PythonCliExtra {
            python: self.python.clone(),
            venv: self.venv.clone(),
            runner: self.runner,
            preempt_on: self.preempt_on,
        }
    }
}

/// CLI arguments for `rewind prove`.
#[derive(Clone, Debug, Args)]
pub struct ProveArgs {
    /// Failing run ID to prove (or reference run ID when verifying a runtime proof).
    #[arg(value_name = "RUN_ID")]
    pub run_id: Option<String>,

    /// Proof mode (`auto`, `schedule`, `perturbation`, or `env`).
    #[arg(long, value_enum, default_value_t = ProveModeArg::Auto)]
    pub mode: ProveModeArg,

    /// Verify an existing `rewind-proof/v1` JSON file against the current code or build.
    #[arg(long, value_name = "PROOF_JSON")]
    pub verify: Option<PathBuf>,

    /// Optional explicit output path for the generated or verified `proof.json`.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Maximum counterfactual probes to execute before returning `INCONCLUSIVE`.
    #[arg(long, default_value_t = 64, value_name = "N")]
    pub max_probes: usize,

    /// Optional explicit deciding step hint to prioritize during schedule causation search.
    #[arg(long, value_name = "STEP")]
    pub deciding_step: Option<u64>,

    /// Policy for handling unmanaged threads (`adopt`, `ignore`, `fail`).
    #[arg(long, value_enum, value_name = "POLICY")]
    pub unmanaged: Option<CliUnmanagedPolicy>,

    /// Path to JSON executor descriptor definitions for virtualizing thread pools.
    #[arg(long, value_name = "PATH")]
    pub executor_descriptors: Option<PathBuf>,

    /// Maximum artificial queue dispatch delay in milliseconds for executor/queue tasks.
    #[arg(long, alias = "queue-delay", value_name = "MS")]
    pub queue_delay_max_ms: Option<u64>,

    /// Deterministic fault-injection specification (JSON file path, inline JSON, or inline rule).
    #[arg(long = "fault-spec", value_name = "PATH_OR_INLINE")]
    pub fault_spec: Vec<String>,

    /// Expected failure signature expression(s) (`stack:...`, `assert:...`, `exception:...`, `rpc_status:...`, `rpc_method:...`).
    #[arg(long = "expected-signature", value_name = "EXPR")]
    pub expected_signature: Vec<String>,

    /// Path to an expected failure signature file (JSON or line-separated expressions).
    #[arg(long = "signature-file", value_name = "PATH")]
    pub signature_file: Option<PathBuf>,

    /// Target runtime override (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Override Rewind run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON (`rewind-proof/v1`) including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// JVM runtime options when proving or verifying a JVM run.
    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    /// Python runtime options when proving or verifying a Python run.
    #[command(flatten, next_help_heading = "Python Options")]
    pub python: ProvePythonArgs,

    /// Maximum parallel probe workers for schedule causation (`1` disables parallel probing).
    #[arg(long, value_name = "N", help_heading = "Worker & Snapshot Options")]
    pub jobs: Option<usize>,

    /// Disable reusing persistent warm worker processes across counterfactual probes.
    #[arg(long, help_heading = "Worker & Snapshot Options")]
    pub no_warm_pool: bool,

    /// Keypoint snapshot acceleration options.
    #[command(flatten, next_help_heading = "Worker & Snapshot Options")]
    pub snapshot: SnapshotCliArgs,
}

/// CLI arguments for `rewind prove build`.
#[derive(Clone, Debug, Args)]
pub struct ProveBuildArgs {
    /// Gradle project root directory containing `./gradlew`.
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Comma-separated known passing task order (`:a,:b,:c`).
    #[arg(long, value_delimiter = ',', value_name = "T1,T2,...")]
    pub passing_order: Option<Vec<String>>,

    /// Comma-separated known failing task order (`:c,:b,:a`).
    #[arg(long, value_delimiter = ',', value_name = "T1,T2,...")]
    pub failing_order: Option<Vec<String>>,

    /// Base seed used when discovering task orders via `build check`.
    #[arg(long, value_name = "U64")]
    pub task_order_seed: Option<u64>,

    /// Number of task-order seeds to search if passing/failing orders are omitted.
    #[arg(long, default_value_t = 10, value_name = "N")]
    pub seeds: u64,

    /// Build output files to SHA-256 hash when detecting silent output divergence.
    #[arg(long = "output-file", value_name = "PATH")]
    pub output_file: Vec<String>,

    /// Extra arguments forwarded to `./gradlew`.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_arg: Vec<String>,

    /// Maximum bisection probes to execute against `./gradlew`.
    #[arg(long, default_value_t = 64, value_name = "N")]
    pub max_probes: usize,

    /// Optional explicit output path for the `rewind-proof/v1` JSON file.
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Emit machine-readable JSON (`rewind-proof/v1`) including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Prioritize conflicting `(writer, reader)` task pairs from `hermeticity-report.json` / `task-io-manifest.json`.
    #[arg(long)]
    pub targeted: bool,

    /// Keypoint snapshot acceleration options.
    #[command(flatten, next_help_heading = "Snapshot Options")]
    pub snapshot: SnapshotCliArgs,

    /// Gradle tasks to prove (`:sub-a:gen :sub-b:use` or `check`).
    #[arg(
        trailing_var_arg = true,
        value_name = "TASKS",
        help_heading = "Arguments"
    )]
    pub tasks: Vec<String>,
}

fn resolve_adapter_detailed(
    choice: RuntimeChoice,
    rec: &RunRecord,
    jvm: &JvmCliExtra,
    python: &PythonCliExtra,
) -> Result<ExistingRunContext> {
    let runtime = match choice {
        RuntimeChoice::Auto => rec.runtime,
        RuntimeChoice::Jvm => RuntimeKind::Jvm,
        RuntimeChoice::Python => RuntimeKind::Python,
    };
    match runtime {
        RuntimeKind::Jvm => JvmBackend { extra: jvm.clone() }.resolve_for_existing_detailed(rec),
        RuntimeKind::Python => PythonBackend {
            extra: python.clone(),
        }
        .resolve_for_existing_detailed(rec),
    }
}

fn extract_flag_path_from_command(command: &[String], flag: &str) -> Option<PathBuf> {
    let (inner, _) = strip_netns_command_wrapper(command);
    let eq_prefix = format!("{flag}=");
    let mut iter = inner.iter();
    while let Some(arg) = iter.next() {
        if arg == flag {
            if let Some(val) = iter.next() {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(PathBuf::from(trimmed));
                }
            }
        } else if let Some(val) = arg.strip_prefix(&eq_prefix) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    None
}

fn extract_project_root_from_command(command: &[String]) -> Option<PathBuf> {
    extract_flag_path_from_command(command, "--project-root")
        .or_else(|| extract_flag_path_from_command(command, "--cwd"))
}

fn apply_proof_replay_config(rec: &mut RunRecord, proof: &CausalProof) {
    let Some(rc) = proof.replay_config.as_ref() else {
        return;
    };
    if rec.command.is_empty() && !rc.command.is_empty() {
        rec.command = rc.command.clone();
    } else if !rc.command.is_empty() {
        let rec_exe_ok = strip_netns_command_wrapper(&rec.command)
            .0
            .first()
            .map(Path::new)
            .is_some_and(|p| p.is_file());
        let rc_exe_ok = strip_netns_command_wrapper(&rc.command)
            .0
            .first()
            .map(Path::new)
            .is_some_and(|p| p.is_file());
        if !rec_exe_ok && rc_exe_ok {
            let existing_proj_root = extract_project_root_from_command(&rec.command);
            rec.command = rc.command.clone();
            if extract_project_root_from_command(&rec.command).is_none() {
                if let Some(proj_root) = existing_proj_root {
                    rec.command.push("--project-root".to_string());
                    rec.command
                        .push(proj_root.to_string_lossy().into_owned());
                }
            }
        } else if extract_project_root_from_command(&rec.command).is_none() {
            if let Some(proj_root) = extract_project_root_from_command(&rc.command) {
                rec.command.push("--project-root".to_string());
                rec.command
                    .push(proj_root.to_string_lossy().into_owned());
            }
        }
    }

    // Embedded replayConfig is authoritative over any stale or colliding store record.
    rec.runtime = rc.runtime;
    if let Some(target) = proof
        .replay_target
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!rc.target.trim().is_empty()).then_some(rc.target.as_str()))
        .or_else(|| proof.target.as_deref().filter(|s| !s.trim().is_empty()))
    {
        rec.target = target.to_string();
    }
    rec.strategy = rc.strategy;
    rec.seed = proof.seed.unwrap_or(rc.seed);
    rec.depth = rc.depth;
    if rc.max_steps > 0 {
        rec.max_steps = rc.max_steps;
    }
    if rc.timeout_virtual_ns > 0 {
        rec.timeout_virtual_ns = rc.timeout_virtual_ns;
    }
    if !rc.granularity.trim().is_empty() {
        rec.granularity = rc.granularity.clone();
    }
    if rc.virtual_cpus > 0 {
        rec.virtual_cpus = rc.virtual_cpus;
    }
    if !rc.timezone.trim().is_empty() {
        rec.timezone = rc.timezone.clone();
    }
    if !rc.locale.trim().is_empty() {
        rec.locale = rc.locale.clone();
    }
    rec.detect_external_io = rc.detect_external_io;
    rec.fail_on_external_io = rc.fail_on_external_io;
    rec.fault_inject = rc.fault_inject.clone();
    if rec.inputs_hash.trim().is_empty() && !rc.inputs_hash.trim().is_empty() {
        rec.inputs_hash = rc.inputs_hash.clone();
    }
    if rec.runtime_version.trim().is_empty() && !rc.runtime_version.trim().is_empty() {
        rec.runtime_version = rc.runtime_version.clone();
    }
    let prev_target_kind = rec.perturbations.target_kind.clone();
    let prev_preempt_on = rec.perturbations.preempt_on.clone();
    rec.perturbations = rc.perturbations.clone();
    if let Some(kind) = (!rc.target_kind.trim().is_empty())
        .then(|| rc.target_kind.clone())
        .or_else(|| {
            rc.perturbations
                .target_kind
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        })
        .or(prev_target_kind)
    {
        rec.perturbations.target_kind = Some(kind);
    }
    if let Some(po) = (!rc.preempt_on.trim().is_empty())
        .then(|| rc.preempt_on.clone())
        .or_else(|| {
            rc.perturbations
                .preempt_on
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        })
        .or(prev_preempt_on)
    {
        rec.perturbations.preempt_on = Some(po);
    }
    if let Some(h) = rc
        .pct_horizon
        .or(rc.perturbations.calibration.pct_horizon)
    {
        rec.perturbations.calibration.pct_horizon = Some(h);
    }
    if let Some(s) = rc
        .first_concurrent_step
        .or(rc.perturbations.calibration.first_concurrent_step)
    {
        rec.perturbations.calibration.first_concurrent_step = Some(s);
    }
    if let Some(s) = rc
        .last_concurrent_step
        .or(rc.perturbations.calibration.last_concurrent_step)
    {
        rec.perturbations.calibration.last_concurrent_step = Some(s);
    }
}

struct UnreconstructibleVerifyAdapter;

impl WorkerAdapter for UnreconstructibleVerifyAdapter {
    fn build_command(
        &self,
        _req: &RunRequest,
        _run_dir: &Path,
        _config_path: &Path,
    ) -> Result<WorkerCommand> {
        bail!("proof execution policy could not be reconstructed for verification")
    }
}

fn overlay_proof_replay_config_on_request(req: &mut RunRequest, rc: &ProofReplayConfig) {
    // Embedded replayConfig is authoritative over any colliding/stale store record.
    req.runtime = rc.runtime;
    if !rc.target.trim().is_empty() {
        req.target = rc.target.clone();
    }
    req.strategy = rc.strategy;
    req.seed = rc.seed;
    req.depth = rc.depth;
    if rc.max_steps > 0 {
        req.max_steps = rc.max_steps;
    }
    if rc.timeout_virtual_ns > 0 {
        req.timeout_virtual_ns = rc.timeout_virtual_ns;
    }
    if !rc.granularity.trim().is_empty() {
        req.granularity = rc.granularity.clone();
    }
    if rc.virtual_cpus > 0 {
        req.virtual_cpus = rc.virtual_cpus;
    }
    if !rc.timezone.trim().is_empty() {
        req.timezone = rc.timezone.clone();
    }
    if !rc.locale.trim().is_empty() {
        req.locale = rc.locale.clone();
    }
    req.detect_external_io = rc.detect_external_io;
    req.fail_on_external_io = rc.fail_on_external_io;
    req.fault_inject = rc.fault_inject.clone();
    req.perturbations = rc.perturbations.clone();
    let target_kind = (!rc.target_kind.trim().is_empty())
        .then(|| rc.target_kind.clone())
        .or_else(|| {
            rc.perturbations
                .target_kind
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        });
    if let Some(kind) = target_kind {
        req.target_kind = kind;
    }
    let preempt_on = (!rc.preempt_on.trim().is_empty())
        .then(|| rc.preempt_on.clone())
        .or_else(|| {
            rc.perturbations
                .preempt_on
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        });
    if let Some(po) = preempt_on {
        req.preempt_on = po;
    }
    if let Some(h) = rc.pct_horizon.or(rc.perturbations.calibration.pct_horizon) {
        req.pct_horizon = Some(h);
    }
    if !rc.conflict_sites.is_empty() {
        req.conflict_sites = rc.conflict_sites.clone();
    }
    if let Some(s) = rc
        .first_concurrent_step
        .or(rc.perturbations.calibration.first_concurrent_step)
    {
        req.first_concurrent_step = Some(s);
    }
    if let Some(s) = rc
        .last_concurrent_step
        .or(rc.perturbations.calibration.last_concurrent_step)
    {
        req.last_concurrent_step = Some(s);
    }
    if rc.port_isolation {
        req.port_isolation = true;
    }
    if rc.port_range_base.is_some() {
        req.port_range_base = rc.port_range_base;
    }
    if rc.port_range_size.is_some() {
        req.port_range_size = rc.port_range_size;
    }
    if rc.netns || strip_netns_command_wrapper(&rc.command).1 {
        req.netns = true;
        req.no_warm_pool = true;
    }
    if rc.no_warm_pool || rc.empty_home || rc.empty_path {
        req.no_warm_pool = true;
    }
    if let Some(wt) = rc.wall_timeout_ms {
        if std::env::var("REWIND_WALL_TIMEOUT_MS").is_err() {
            req.wall_timeout_ms = wt;
        }
    }
    if let Some(ub) = rc.unmanaged_block_ms {
        if std::env::var("REWIND_UNMANAGED_BLOCK_MS").is_err() {
            req.unmanaged_block_ms = ub;
        }
    }
    if req.inputs_hash.trim().is_empty() && !rc.inputs_hash.trim().is_empty() {
        req.inputs_hash = rc.inputs_hash.clone();
    }
    if req.runtime_version.trim().is_empty() && !rc.runtime_version.trim().is_empty() {
        req.runtime_version = rc.runtime_version.clone();
    }
}

fn resolve_validated_store_for_proof(
    proof: &CausalProof,
    store_override: Option<&Path>,
) -> Option<(RunStore, RunRecord, PathBuf)> {
    let dirs = if store_override.is_some() || env_store_dir().is_some() {
        vec![resolve_store_dir(store_override)]
    } else {
        candidate_store_dirs(None)
    };
    let candidates = [
        (proof.original_run_id.as_deref(), StoredRecordRole::Original),
        (
            proof.fail_twin.as_ref().map(|t| t.run_id.as_str()),
            StoredRecordRole::FailTwin,
        ),
        (
            proof.pass_twin.as_ref().map(|t| t.run_id.as_str()),
            StoredRecordRole::PassTwin,
        ),
    ];
    for (id_opt, role) in candidates {
        let Some(id) = id_opt else {
            continue;
        };
        for dir in &dirs {
            if !dir.is_dir() {
                continue;
            }
            let store = RunStore::new(dir.clone());
            if let Ok((rec, run_dir)) = store.read_run_record(id) {
                if validate_stored_record_against_proof(proof, &rec, role).is_ok() {
                    return Some((store, rec, run_dir));
                }
            }
        }
    }
    None
}

fn build_prove_template_req_with_dir(
    args: &ProveArgs,
    rec: &RunRecord,
    parent_dir: Option<&Path>,
    target_kind: String,
    preempt_on: String,
    current_inputs_hash: Option<String>,
    current_runtime_version: Option<String>,
) -> Result<Option<RunRequest>> {
    let policy = load_recorded_launch_policy(rec, parent_dir);
    let effective_inputs_hash = current_inputs_hash.unwrap_or_else(|| rec.inputs_hash.clone());
    let effective_runtime_version =
        current_runtime_version.unwrap_or_else(|| rec.runtime_version.clone());
    if let Some(drift) = detect_inputs_drift(&rec.inputs_hash, &effective_inputs_hash) {
        eprintln!(
            "warning: inputsDrift detected in prove for {} (parent={} current={})",
            rec.run_id, drift.parent_inputs_hash, drift.current_inputs_hash
        );
    }

    let fault_specs = parse_fault_spec_args(&args.fault_spec)?;
    let executor_descriptors = args.executor_descriptors.as_ref().map(|path| {
        if path.exists() {
            std::fs::canonicalize(path)
                .unwrap_or_else(|_| path.clone())
                .to_string_lossy()
                .into_owned()
        } else {
            path.to_string_lossy().into_owned()
        }
    });

    let mut perturbations = rec.perturbations.clone();
    if perturbations.clock_epoch_ms.is_none() {
        perturbations.clock_epoch_ms = policy.clock_epoch_ms;
    }
    if let Some(policy) = args.unmanaged {
        perturbations.unmanaged_policy = Some(policy.into());
    }
    if executor_descriptors.is_some() {
        perturbations.executor_descriptors = executor_descriptors;
    }
    if args.queue_delay_max_ms.is_some() {
        perturbations.queue_delay_max_ms = args.queue_delay_max_ms;
    }
    if !args.fault_spec.is_empty() {
        perturbations.fault_specs = fault_specs;
    }
    let preempt_on = args
        .python
        .preempt_on
        .map(|p| p.as_str())
        .or(rec.preempt_on())
        .or(policy.preempt_on.as_deref())
        .unwrap_or(&preempt_on)
        .to_owned();
    let target_kind_explicit = match rec.runtime {
        RuntimeKind::Jvm => args.jvm.junit,
        RuntimeKind::Python => !matches!(args.python.runner, rewindpy_cli::project::RunnerMode::Auto),
    };
    let target_kind = rec
        .target_kind()
        .or_else(|| (!target_kind_explicit).then_some(policy.target_kind.as_deref()).flatten())
        .unwrap_or(&target_kind)
        .to_owned();

    Ok(Some(RunRequest {
        runtime: rec.runtime,
        target: rec.target.clone(),
        mode: RunMode::Check,
        strategy: rec.strategy,
        seed: rec.seed,
        depth: rec.depth,
        max_steps: rec.max_steps,
        timeout_virtual_ns: rec.timeout_virtual_ns,
        debug: false,
        inputs_hash: effective_inputs_hash,
        runtime_version: effective_runtime_version,
        unmanaged_block_ms: std::env::var("REWIND_UNMANAGED_BLOCK_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .or(policy.unmanaged_block_ms)
            .unwrap_or(2000),
        target_kind,
        preempt_on,
        detect_external_io: rec.detect_external_io,
        fail_on_external_io: rec.fail_on_external_io,
        fault_inject: rec.fault_inject.clone(),
        granularity: if rec.granularity.is_empty() {
            "full".to_string()
        } else {
            rec.granularity.clone()
        },
        virtual_cpus: if rec.virtual_cpus == 0 {
            DEFAULT_VIRTUAL_CPUS
        } else {
            rec.virtual_cpus
        },
        timezone: if rec.timezone.is_empty() {
            DEFAULT_TIMEZONE.to_string()
        } else {
            rec.timezone.clone()
        },
        locale: if rec.locale.is_empty() {
            DEFAULT_LOCALE.to_string()
        } else {
            rec.locale.clone()
        },
        perturbations,
        pct_horizon: policy.pct_horizon,
        conflict_sites: policy.conflict_sites,
        first_concurrent_step: policy.first_concurrent_step,
        last_concurrent_step: policy.last_concurrent_step,
        pass_fast: false,
        no_cache: true,
        wall_timeout_ms: wall_timeout_ms_from_env(),
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: policy.port_isolation,
        port_range_base: policy.port_range_base,
        port_range_size: policy.port_range_size,
        netns: policy.netns,
        snapshot: args.snapshot.to_run_config(),
        no_warm_pool: args.no_warm_pool || policy.no_warm_pool,
    }))
}

#[cfg(test)]
fn build_prove_template_req(
    args: &ProveArgs,
    rec: &RunRecord,
    target_kind: String,
    preempt_on: String,
) -> Result<Option<RunRequest>> {
    build_prove_template_req_with_dir(args, rec, None, target_kind, preempt_on, None, None)
}

fn normalize_task_order(order: &Option<Vec<String>>) -> Option<Vec<String>> {
    let cleaned: Vec<String> = order
        .as_ref()?
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn build_check_build_next(dir: &Path, tasks: &[String]) -> String {
    let dir_arg = shell_quote_arg(&dir.to_string_lossy());
    if tasks.is_empty() {
        format!("rewind build check --dir {dir_arg} --seeds 10")
    } else {
        let quoted_tasks: Vec<String> = tasks.iter().map(|t| shell_quote_arg(t)).collect();
        format!(
            "rewind build check --dir {dir_arg} --seeds 10 -- {}",
            quoted_tasks.join(" ")
        )
    }
}

/// Build actionable `next:` CLI commands for a `CausalProof`.
pub fn build_prove_next_pointers(
    proof: &CausalProof,
    proof_path: Option<&Path>,
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    let mut next = Vec::new();

    if let Some(ev) = &proof.build_evidence {
        let dir = Path::new(&ev.project_dir);
        let tasks = if !ev.tasks.is_empty() {
            ev.tasks.as_slice()
        } else {
            ev.pass_order.as_slice()
        };
        if proof.verdict.is_proven() {
            if let Some(p) = proof_path {
                next.push(format!(
                    "rewind prove --verify {}",
                    shell_quote_arg(&p.to_string_lossy())
                ));
            }
            next.push(format!(
                "rewind build diagnose --dir {}",
                shell_quote_arg(&ev.project_dir)
            ));
        }
        next.push(build_check_build_next(dir, tasks));
        return next;
    }

    if proof.verdict.is_proven() {
        if let Some(p) = proof_path {
            next.push(format!(
                "rewind prove --verify {}{sflag}",
                shell_quote_arg(&p.to_string_lossy())
            ));
        }
        if let Some(pivot) = &proof.pivot {
            if let Some(rid) = proof
                .fail_twin
                .as_ref()
                .map(|t| t.run_id.as_str())
                .or(proof.original_run_id.as_deref())
            {
                next.push(format!(
                    "rewind inspect where {rid} --step {}{sflag}",
                    pivot.step
                ));
            }
        }
        if let Some(target) = proof.target.as_deref().filter(|t| !t.trim().is_empty()) {
            next.push(format!(
                "rewind check --seeds 200 -- {}",
                shell_quote_arg(target)
            ));
        }
    } else if proof.verdict == ProofVerdict::Fixed {
        if let Some(target) = proof.target.as_deref().filter(|t| !t.trim().is_empty()) {
            next.push(format!(
                "rewind check --seeds 200 -- {}",
                shell_quote_arg(target)
            ));
        } else {
            next.push(format!("rewind inspect ls{sflag}"));
        }
    } else {
        if let Some(rid) = proof.original_run_id.as_deref() {
            next.push(format!("rewind inspect where {rid}{sflag}"));
        }
        next.push(format!("rewind inspect ls{sflag}"));
    }

    next
}

fn build_prove_next_pointers_with_recommended(
    proof: &CausalProof,
    proof_path: Option<&Path>,
    store: Option<&Path>,
    recommended_seeds: Option<u64>,
) -> Vec<String> {
    let mut next = build_prove_next_pointers(proof, proof_path, store);
    if proof.verdict == ProofVerdict::Fixed && proof.build_evidence.is_none() {
        if let Some(seeds) = recommended_seeds {
            if let Some(target) = proof.target.as_deref().filter(|t| !t.trim().is_empty()) {
                let target_cmd = format!(
                    "rewind check --seeds {seeds} -- {}",
                    shell_quote_arg(target)
                );
                let default_cmd = format!(
                    "rewind check --seeds 200 -- {}",
                    shell_quote_arg(target)
                );
                for cmd in &mut next {
                    if *cmd == default_cmd {
                        *cmd = target_cmd.clone();
                    }
                }
            }
        }
    }
    next
}

fn compute_verify_recommended_seeds(store: &RunStore, target: Option<&str>) -> Option<u64> {
    let target = target?.trim();
    if target.is_empty() {
        return None;
    }
    let runs = store.list_runs(None, Some(target), 0).ok()?;
    let matching: Vec<RunRecord> = runs
        .into_iter()
        .filter(|r| {
            r.target == target && !matches!(r.strategy, StrategyKind::Replay | StrategyKind::Fork)
        })
        .collect();
    let breakdown = OutcomeBreakdown::from_records(&matching);
    let total = breakdown.valid_runs();
    let hits = breakdown.target_failure;
    Some(recommended_verify_seeds(hits, total, 0.95))
}

fn build_prove_build_next_pointers(
    args: &ProveBuildArgs,
    proof: &CausalProof,
    proof_path: Option<&Path>,
) -> Vec<String> {
    let mut next = Vec::new();
    if let Some(p) = proof_path {
        next.push(format!(
            "rewind prove --verify {}",
            shell_quote_arg(&p.to_string_lossy())
        ));
    }
    let dir_arg = shell_quote_arg(&args.dir.to_string_lossy());
    next.push(format!("rewind build diagnose --dir {dir_arg}"));

    let tasks = if !args.tasks.is_empty() {
        args.tasks.as_slice()
    } else if let Some(ev) = &proof.build_evidence {
        if !ev.tasks.is_empty() {
            ev.tasks.as_slice()
        } else {
            ev.pass_order.as_slice()
        }
    } else {
        &[]
    };
    next.push(build_check_build_next(&args.dir, tasks));
    next
}

fn format_twin_line(label: &str, twin: &rewind_core::prove::TwinRunSummary) -> String {
    let failure_note = twin
        .failure
        .as_ref()
        .map(|f| format!(" failure=[{}: {}]", f.kind, f.message))
        .unwrap_or_default();
    format!(
        "{label}: runId={} status={} steps={} eventHash={}{}",
        twin.run_id, twin.status, twin.steps, twin.event_hash, failure_note
    )
}

/// Format a [`CausalProof`] for human-readable terminal output.
pub fn render_proof_human(proof: &CausalProof, proof_path: Option<&Path>) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "verdict={} causeKind={} minimalDiffSize={} commonPrefixSteps={} probesExecuted={}",
        proof.verdict,
        proof.cause_kind,
        proof.minimal_diff_size,
        proof.common_prefix_steps,
        proof.probes_executed
    ));
    lines.push(format!(
        "necessityProven={} sufficiencyProven={}",
        proof.necessity_proven, proof.sufficiency_proven
    ));
    lines.push(format!(
        "verification: passReplayedIdentical={} failReplayedIdentical={} prefixIdentical={}",
        proof.verification.pass_replayed_identical,
        proof.verification.fail_replayed_identical,
        proof.verification.prefix_identical
    ));

    if proof.original_run_id.is_some() || proof.target.is_some() || proof.seed.is_some() {
        let mut meta = Vec::new();
        if let Some(id) = &proof.original_run_id {
            meta.push(format!("originalRunId={id}"));
        }
        if let Some(target) = &proof.target {
            meta.push(format!("target={target}"));
        }
        if let Some(seed) = proof.seed {
            meta.push(format!("seed={seed}"));
        }
        lines.push(meta.join(" "));
    }

    if let Some(pass_twin) = &proof.pass_twin {
        lines.push(format_twin_line("passTwin", pass_twin));
    }
    if let Some(fail_twin) = &proof.fail_twin {
        lines.push(format_twin_line("failTwin", fail_twin));
    }

    if let Some(pivot) = &proof.pivot {
        lines.push(format!(
            "pivot: step={} pass={}(loc={}, op={}) fail={}(loc={}, op={})",
            pivot.step,
            pivot.pass_tid,
            pivot.pass_loc,
            pivot.pass_op,
            pivot.fail_tid,
            pivot.fail_loc,
            pivot.fail_op
        ));
    }

    if let Some(flipped) = &proof.flipped_order {
        lines.push(format!(
            "flippedOrder: resource={} first=[{}] second=[{}]",
            flipped.shared_resource, flipped.first_event, flipped.second_event
        ));
    }

    if let Some(factor) = &proof.factor {
        lines.push(format!(
            "factor: kind={} name={} passValue={} failValue={}",
            factor.kind, factor.name, factor.pass_value, factor.fail_value
        ));
    }

    if let Some(ev) = &proof.build_evidence {
        lines.push(format!("buildEvidence.projectDir: {}", ev.project_dir));
        if !ev.swapped_pair.0.is_empty() || !ev.swapped_pair.1.is_empty() {
            lines.push(format!(
                "buildEvidence.swappedPair: ({}, {})",
                ev.swapped_pair.0, ev.swapped_pair.1
            ));
        }
        lines.push(format!(
            "buildEvidence.passOrder: [{}]",
            ev.pass_order.join(", ")
        ));
        lines.push(format!(
            "buildEvidence.failOrder: [{}]",
            ev.fail_order.join(", ")
        ));
        if !ev.second_fail_order.is_empty() {
            lines.push(format!(
                "buildEvidence.secondFailOrder: [{}]",
                ev.second_fail_order.join(", ")
            ));
        }
        if !ev.kotlin_fix.trim().is_empty() {
            lines.push(format!("kotlinFix:\n{}", ev.kotlin_fix));
        }
        if !ev.groovy_fix.trim().is_empty() {
            lines.push(format!("groovyFix:\n{}", ev.groovy_fix));
        }
        if !ev.inputs_fix.trim().is_empty() {
            lines.push(format!("inputsFix:\n{}", ev.inputs_fix));
        }
        if let Some(excerpt) = &ev.failure_excerpt {
            lines.push(format!("failureExcerpt: {excerpt}"));
        }
    }

    if !proof.minimal_events_diff.is_empty() {
        lines.push("minimalEventsDiff:".to_string());
        for row in &proof.minimal_events_diff {
            lines.push(format!(
                "  step={} identical={} pass={} fail={}",
                row.step,
                row.identical,
                row.pass_event.as_deref().unwrap_or("<none>"),
                row.fail_event.as_deref().unwrap_or("<none>")
            ));
        }
    }

    if let Some(ref st) = proof.snapshot_stats {
        lines.push(format!(
            "snapshotStats: cowClones={} prefixHits={} suffixOnlyRuns={} fullRuns={} totalCloneMs={}",
            st.cow_clones, st.prefix_hits, st.suffix_only_runs, st.full_runs, st.total_clone_ms
        ));
    }

    if proof.outcome_breakdown.total_runs() > 0 {
        let bd = &proof.outcome_breakdown;
        lines.push(format!(
            "outcomeBreakdown: targetPass={} targetFailure={} instrumentationAbort={} environmentFailure={} harnessError={} targetNotReached={} validRuns={}",
            bd.target_pass,
            bd.target_failure,
            bd.instrumentation_abort,
            bd.environment_failure,
            bd.harness_error,
            bd.target_not_reached,
            bd.valid_runs()
        ));
    }

    if let Some(matched) = proof.signature_matched {
        lines.push(format!("signature_matched: {matched}"));
    }
    lines.push(format!("explanation: {}", proof.explanation));
    if let Some(path) = proof_path {
        lines.push(format!("proofPath: {}", path.display()));
    }

    lines.join("\n")
}

fn emit_proof_output(
    proof: &CausalProof,
    proof_path: Option<&Path>,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    emit_proof_output_with_recommended(proof, proof_path, next, None, json_mode, out)
}

fn emit_proof_output_with_recommended(
    proof: &CausalProof,
    proof_path: Option<&Path>,
    next: &[String],
    recommended_verify_seeds_val: Option<u64>,
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = attach_next_json(serde_json::to_value(proof)?, next.to_vec());
        if let Value::Object(ref mut map) = val {
            if let Some(path) = proof_path {
                map.insert(
                    "proofPath".to_string(),
                    Value::String(path.to_string_lossy().into_owned()),
                );
            }
            if let Some(rec_seeds) = recommended_verify_seeds_val {
                map.insert(
                    "recommendedVerifySeeds".to_string(),
                    Value::Number(rec_seeds.into()),
                );
            }
        }
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    let rendered = render_proof_human(proof, proof_path);
    for line in rendered.lines() {
        if !write_line_ignoring_broken_pipe(out, format_args!("{line}"))? {
            return flush_ignoring_broken_pipe(out);
        }
    }
    if let Some(rec_seeds) = recommended_verify_seeds_val {
        if !write_line_ignoring_broken_pipe(
            out,
            format_args!("recommendedVerifySeeds: {rec_seeds}"),
        )? {
            return flush_ignoring_broken_pipe(out);
        }
    }
    print_next_pointers(out, next)?;
    flush_ignoring_broken_pipe(out)
}

/// Handle `rewind prove`.
pub fn handle_prove(args: &ProveArgs) -> Result<i32> {
    if args.max_probes < 1 {
        bail!("prove requires --max-probes >= 1");
    }

    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if let Some(verify_path) = args.verify.as_deref() {
        let input_proof = CausalProof::read_proof_file(verify_path)?;
        let verify_canon = std::fs::canonicalize(verify_path).ok();
        let mut preserve_guard = PreservedFileGuard::capture(verify_path);
        let mut resolved_store: Option<RunStore> = None;
        // Build proofs and proofs with nothing to re-execute need no store/adapter; every runtime
        // proof (including FIXED / verification INCONCLUSIVE inputs) is re-executed.
        let verified = if !rewind_core::prove::verify_needs_runtime(&input_proof) {
            verify_proof(None, None, &input_proof, None)?
        } else {
            let resolved = if let Some(explicit_id) = args.run_id.as_deref() {
                let (store, rec, run_dir, _) =
                    resolve_store_for_run(explicit_id, args.store.as_deref(), None)?;
                Some((store, rec, Some(run_dir)))
            } else if let Some((store, rec, run_dir)) =
                resolve_validated_store_for_proof(&input_proof, args.store.as_deref())
            {
                Some((store, rec, Some(run_dir)))
            } else {
                input_proof.synthesize_run_record().map(|synth_rec| {
                    (
                        RunStore::new(resolve_store_dir(args.store.as_deref())),
                        synth_rec,
                        None,
                    )
                })
            };

            if let Some((store, mut rec, run_dir_opt)) = resolved {
                apply_proof_replay_config(&mut rec, &input_proof);
                let existing =
                    resolve_adapter_detailed(args.runtime, &rec, &args.jvm, &args.python.extra())?;
                let mut template_req = build_prove_template_req_with_dir(
                    args,
                    &rec,
                    run_dir_opt.as_deref(),
                    existing.target_kind,
                    existing.preempt_on,
                    existing.inputs_hash,
                    existing.runtime_version,
                )?;
                if let (Some(req), Some(rc)) =
                    (template_req.as_mut(), input_proof.replay_config.as_ref())
                {
                    overlay_proof_replay_config_on_request(req, rc);
                    if let Some(seed) = input_proof.seed {
                        req.seed = seed;
                    }
                }
                let res = verify_proof_with_template(
                    Some(&store),
                    Some(existing.adapter.as_ref()),
                    &input_proof,
                    template_req.as_ref(),
                    None,
                )?;
                resolved_store = Some(store);
                res
            } else {
                let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
                verify_proof_with_template(
                    Some(&store),
                    Some(&UnreconstructibleVerifyAdapter),
                    &input_proof,
                    None,
                    None,
                )?
            }
        };

        if let Some(out_path) = args.out.as_deref() {
            verified.write_proof_file(out_path)?;
            let same_file = match (&verify_canon, std::fs::canonicalize(out_path).ok()) {
                (Some(a), Some(b)) => a == &b,
                _ => out_path == verify_path,
            };
            if same_file {
                if let Some(ref mut guard) = preserve_guard {
                    guard.disarm();
                }
            }
        }

        let rec_verify_seeds = if verified.verdict == ProofVerdict::Fixed
            && verified.build_evidence.is_none()
        {
            let store_for_stats = resolved_store.or_else(|| {
                let ref_id = args
                    .run_id
                    .as_deref()
                    .or(verified.original_run_id.as_deref())
                    .or_else(|| verified.fail_twin.as_ref().map(|t| t.run_id.as_str()))
                    .or_else(|| verified.pass_twin.as_ref().map(|t| t.run_id.as_str()));
                ref_id
                    .and_then(|id| resolve_store_for_run(id, args.store.as_deref(), None).ok())
                    .map(|(s, ..)| s)
                    .or_else(|| Some(RunStore::new(resolve_store_dir(args.store.as_deref()))))
            });
            store_for_stats
                .as_ref()
                .and_then(|s| compute_verify_recommended_seeds(s, verified.target.as_deref()))
        } else {
            None
        };

        let saved_path = args.out.as_deref();
        let next_proof_path = saved_path.or(Some(verify_path));
        let next = build_prove_next_pointers_with_recommended(
            &verified,
            next_proof_path,
            args.store.as_deref(),
            rec_verify_seeds,
        );
        emit_proof_output_with_recommended(
            &verified,
            saved_path,
            &next,
            rec_verify_seeds,
            args.json,
            &mut out,
        )?;
        return Ok(if verified.verdict == ProofVerdict::Fixed {
            0
        } else {
            1
        });
    }

    let run_id = args
        .run_id
        .as_deref()
        .context("prove requires <RUN_ID> or --verify <PROOF_JSON>")?;
    let (store, rec, run_dir, _) = resolve_store_for_run(run_id, args.store.as_deref(), None)?;
    let existing = resolve_adapter_detailed(args.runtime, &rec, &args.jvm, &args.python.extra())?;
    let expected_sig = crate::commands::load_expected_signature(
        &args.expected_signature,
        args.signature_file.as_deref(),
    )?;
    let template_req = build_prove_template_req_with_dir(
        args,
        &rec,
        Some(&run_dir),
        existing.target_kind,
        existing.preempt_on,
        existing.inputs_hash,
        existing.runtime_version,
    )?;
    let no_warm_pool = args.no_warm_pool || template_req.as_ref().is_some_and(|r| r.no_warm_pool);
    let cfg = ProveConfig {
        max_probes: args.max_probes,
        out_path: args.out.clone(),
        record_branch_points: true,
        template_req,
        deciding_step: args.deciding_step,
        snapshot: args.snapshot.to_run_config(),
        jobs: args.jobs,
        no_warm_pool,
        debug: false,
        expected_signature: expected_sig,
    };

    let proof = match args.mode {
        ProveModeArg::Auto => prove_auto(&store, existing.adapter.as_ref(), &rec.run_id, &cfg)?,
        ProveModeArg::Schedule => {
            prove_schedule_causation(&store, existing.adapter.as_ref(), &rec.run_id, &cfg)?
        }
        ProveModeArg::Perturbation => {
            prove_perturbation_causation(&store, existing.adapter.as_ref(), &rec.run_id, &cfg)?
        }
        ProveModeArg::Env => {
            prove_env_causation(&store, existing.adapter.as_ref(), &rec.run_id, &cfg)?
        }
    };

    let proof_path = args
        .out
        .clone()
        .unwrap_or_else(|| run_dir.join("proof.json"));
    if !proof_path.is_file() && (args.out.is_some() || proof.verdict != ProofVerdict::Inconclusive)
    {
        proof.write_proof_file(&proof_path)?;
    }
    let saved_path = proof_path.is_file().then_some(proof_path.as_path());
    let next = build_prove_next_pointers(&proof, saved_path, args.store.as_deref());
    emit_proof_output(&proof, saved_path, &next, args.json, &mut out)?;

    Ok(if proof.verdict != ProofVerdict::Inconclusive {
        0
    } else {
        1
    })
}

/// Handle `rewind prove build`.
pub fn handle_prove_build(args: &ProveBuildArgs) -> Result<i32> {
    if args.max_probes < 1 {
        bail!("prove build requires --max-probes >= 1");
    }

    let cfg = ProveBuildConfig {
        project_dir: args.dir.to_string_lossy().into_owned(),
        tasks: args.tasks.clone(),
        passing_order: normalize_task_order(&args.passing_order),
        failing_order: normalize_task_order(&args.failing_order),
        task_order_seed: args.task_order_seed,
        output_files: args.output_file.clone(),
        gradle_args: args.gradle_arg.clone(),
        check_seeds: args.seeds,
        max_probes: args.max_probes,
        out_path: args.out.clone(),
        snapshot: args.snapshot.to_run_config(),
        targeted: args.targeted,
    };

    let proof = prove_build_causation(&cfg)?;
    let default_build_proof = args.dir.join("build/reports/rewind/proof.json");
    let proof_path = args
        .out
        .clone()
        .or_else(|| default_build_proof.is_file().then_some(default_build_proof));
    let next = build_prove_build_next_pointers(args, &proof, proof_path.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    emit_proof_output(&proof, proof_path.as_deref(), &next, args.json, &mut out)?;

    Ok(if proof.verdict != ProofVerdict::Inconclusive {
        0
    } else {
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::prove::{
        BuildCausalEvidence, FactorIntervention, FlippedOrder, MinimalEventDiffRow, ProofPivot,
        ProofVerification, TwinRunSummary, PROOF_SCHEMA_VERSION,
    };
    use rewind_core::schema::RunStatus;
    use std::collections::BTreeMap;

    fn sample_schedule_proof() -> CausalProof {
        CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::ProvenCausal,
            cause_kind: "single_schedule_decision".to_string(),
            common_prefix_steps: 2,
            minimal_diff_size: 1,
            pivot: Some(ProofPivot {
                step: 2,
                pass_tid: "T1".to_string(),
                pass_loc: "race.py:10".to_string(),
                pass_op: "write".to_string(),
                fail_tid: "T0".to_string(),
                fail_loc: "race.py:20".to_string(),
                fail_op: "read".to_string(),
            }),
            flipped_order: Some(FlippedOrder {
                first_event: "T0 read counter".to_string(),
                second_event: "T1 write counter".to_string(),
                shared_resource: "counter".to_string(),
            }),
            minimal_events_diff: vec![MinimalEventDiffRow {
                step: 2,
                identical: false,
                pass_event: Some("T1 write".to_string()),
                fail_event: Some("T0 read".to_string()),
            }],
            pass_twin: Some(TwinRunSummary {
                run_id: "pass1234".to_string(),
                event_hash: "sha256:pass".to_string(),
                status: RunStatus::Pass,
                steps: 4,
                failure: None,
            }),
            fail_twin: Some(TwinRunSummary {
                run_id: "fail5678".to_string(),
                event_hash: "sha256:fail".to_string(),
                status: RunStatus::Fail,
                steps: 4,
                failure: None,
            }),
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification {
                pass_replayed_identical: true,
                fail_replayed_identical: true,
                prefix_identical: true,
            },
            explanation: "Flipping step 2 from T0 to T1 turns FAIL into PASS.".to_string(),
            original_run_id: Some("orig0001".to_string()),
            target: Some("race.py::test_race".to_string()),
            seed: Some(7),
            factor: None,
            build_evidence: None,
            probes_executed: 4,
            outcome_breakdown: Default::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        }
    }

    #[test]
    fn render_proof_human_displays_schedule_and_build_fields() {
        let proof = sample_schedule_proof();
        let text = render_proof_human(&proof, Some(Path::new("/tmp/proof.json")));
        for expected in [
            "verdict=PROVEN_CAUSAL",
            "causeKind=single_schedule_decision",
            "minimalDiffSize=1",
            "commonPrefixSteps=2",
            "necessityProven=true",
            "sufficiencyProven=true",
            "passTwin: runId=pass1234",
            "failTwin: runId=fail5678",
            "pivot: step=2",
            "flippedOrder: resource=counter",
            "minimalEventsDiff:",
            "verification: passReplayedIdentical=true",
            "explanation: Flipping step 2",
            "proofPath: /tmp/proof.json",
        ] {
            assert!(text.contains(expected), "missing `{expected}` in:\n{text}");
        }

        let build_proof = CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::ProvenBuildCausal,
            cause_kind: "adjacent_task_swap".to_string(),
            common_prefix_steps: 0,
            minimal_diff_size: 1,
            pivot: None,
            flipped_order: None,
            minimal_events_diff: Vec::new(),
            pass_twin: None,
            fail_twin: None,
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification::default(),
            explanation: "Swapping :a and :b fails.".to_string(),
            original_run_id: None,
            target: Some(":a :b".to_string()),
            seed: None,
            factor: Some(FactorIntervention {
                kind: "task_order".to_string(),
                name: "adjacent_swap".to_string(),
                pass_value: ":a,:b".to_string(),
                fail_value: ":b,:a".to_string(),
            }),
            build_evidence: Some(BuildCausalEvidence {
                project_dir: ".".to_string(),
                tasks: vec![":a".into(), ":b".into()],
                gradle_args: Vec::new(),
                configuration_cache_enabled: None,
                pass_order: vec![":a".into(), ":b".into()],
                fail_order: vec![":b".into(), ":a".into()],
                second_fail_order: Vec::new(),
                swapped_pair: (":a".into(), ":b".into()),
                kotlin_fix: "tasks.named(\":b\") { mustRunAfter(\":a\") }".into(),
                groovy_fix: "tasks.named(':b') { mustRunAfter(':a') }".into(),
                inputs_fix: "outputs.dir(...)".into(),
                pass_output_hashes: BTreeMap::new(),
                fail_output_hashes: BTreeMap::new(),
                divergent_output_paths: Vec::new(),
                failure_excerpt: Some("missing output".into()),
            }),
            probes_executed: 3,
            outcome_breakdown: Default::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        };
        let build_text = render_proof_human(&build_proof, None);
        for expected in [
            "verdict=PROVEN_BUILD_CAUSAL",
            "buildEvidence.swappedPair: (:a, :b)",
            "buildEvidence.passOrder: [:a, :b]",
            "buildEvidence.failOrder: [:b, :a]",
            "kotlinFix:",
            "groovyFix:",
            "inputsFix:",
            "factor: kind=task_order",
        ] {
            assert!(
                build_text.contains(expected),
                "missing `{expected}` in:\n{build_text}"
            );
        }
    }

    #[test]
    fn build_prove_next_pointers_covers_proven_fixed_and_inconclusive() {
        let mut proof = sample_schedule_proof();
        let next = build_prove_next_pointers(
            &proof,
            Some(Path::new("/tmp/proof.json")),
            Some(Path::new("/tmp/store")),
        );
        assert_eq!(
            next,
            vec![
                "rewind prove --verify /tmp/proof.json --store /tmp/store",
                "rewind inspect where fail5678 --step 2 --store /tmp/store",
                "rewind check --seeds 200 -- race.py::test_race",
            ]
        );

        proof.verdict = ProofVerdict::Fixed;
        let fixed_next = build_prove_next_pointers(&proof, None, None);
        assert_eq!(
            fixed_next,
            vec!["rewind check --seeds 200 -- race.py::test_race"]
        );

        proof.verdict = ProofVerdict::Inconclusive;
        let inc_next = build_prove_next_pointers(&proof, None, Some(Path::new("/tmp/store")));
        assert_eq!(
            inc_next,
            vec![
                "rewind inspect where orig0001 --store /tmp/store",
                "rewind inspect ls --store /tmp/store",
            ]
        );
    }

    #[test]
    fn emit_proof_output_serializes_schema_and_next_json() {
        let proof = sample_schedule_proof();
        let next = build_prove_next_pointers(&proof, Some(Path::new("/tmp/proof.json")), None);
        let mut buf = Vec::new();
        emit_proof_output(&proof, Some(Path::new("/tmp/proof.json")), &next, true, &mut buf)
            .unwrap();
        let val: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(val["schemaVersion"], "rewind-proof/v1");
        assert_eq!(val["verdict"], "PROVEN_CAUSAL");
        assert_eq!(val["minimalDiffSize"], 1);
        assert_eq!(val["proofPath"], "/tmp/proof.json");
        assert_eq!(val["next"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn normalize_task_order_trims_and_filters_empty() {
        assert_eq!(
            normalize_task_order(&Some(vec![" :a ".into(), "".into(), ":b".into()])),
            Some(vec![":a".into(), ":b".into()])
        );
        assert_eq!(normalize_task_order(&Some(vec!["  ".into()])), None);
        assert_eq!(normalize_task_order(&None), None);
    }

    #[test]
    fn verify_fixed_computes_adaptive_recommended_verify_seeds_and_outputs() {
        use clap::Parser;
        use rewind_core::schema::{
            PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
            DEFAULT_VIRTUAL_CPUS,
        };
        use tempfile::tempdir;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ProveArgs,
        }

        let parsed = Wrap::try_parse_from([
            "prove",
            "orig0001",
            "--deciding-step",
            "14",
        ])
        .unwrap();
        assert_eq!(parsed.args.deciding_step, Some(14));

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let make_rec = |id: &str, status: RunStatus, strategy: StrategyKind| {
            let (_id, run_dir) = store.allocate_run_dir(id).unwrap();
            let rec = RunRecord {
                format_version: 1,
                run_id: id.to_string(),
                runtime: RuntimeKind::Python,
                runtime_version: "3.12".to_string(),
                target: "race.py::test_race".to_string(),
                command: vec!["python".to_string()],
                inputs_hash: "sha256:00".to_string(),
                strategy,
                seed: 0,
                depth: 3,
                max_steps: 100,
                timeout_virtual_ns: 1_000_000,
                parent_run_id: None,
                fork_from_step: None,
                status,
                exit_code: if status.is_pass() { 0 } else { 1 },
                steps: 4,
                virtual_time_ns: 0,
                event_count: 1,
                event_hash: "sha256:ev".to_string(),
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
                perturbations: PerturbationConfig::default(),
            };
            store.write_run_record(&run_dir, &rec).unwrap();
        };

        // 1 failure out of 100 matching check runs -> p_hat=0.01 -> recommended=299.
        // Also add HarnessError, Replay, and Fork runs that must be excluded.
        make_rec("fail0000", RunStatus::Fail, StrategyKind::Pct);
        for i in 1..100 {
            make_rec(&format!("pass{i:04}"), RunStatus::Pass, StrategyKind::Pct);
        }
        make_rec("harn0001", RunStatus::HarnessError, StrategyKind::Pct);
        make_rec("repl0001", RunStatus::Fail, StrategyKind::Replay);
        make_rec("fork0001", RunStatus::Fail, StrategyKind::Fork);

        let rec_seeds = compute_verify_recommended_seeds(&store, Some("race.py::test_race"));
        assert_eq!(rec_seeds, Some(299));

        let mut proof = sample_schedule_proof();
        proof.verdict = ProofVerdict::Fixed;
        let next = build_prove_next_pointers_with_recommended(&proof, None, None, rec_seeds);
        assert_eq!(
            next,
            vec!["rewind check --seeds 299 -- race.py::test_race"]
        );

        let mut txt_buf = Vec::new();
        emit_proof_output_with_recommended(&proof, None, &next, rec_seeds, false, &mut txt_buf)
            .unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(txt.contains("recommendedVerifySeeds: 299"));
        assert!(txt.contains("next: rewind check --seeds 299 -- race.py::test_race"));

        let mut json_buf = Vec::new();
        emit_proof_output_with_recommended(&proof, None, &next, rec_seeds, true, &mut json_buf)
            .unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["recommendedVerifySeeds"], 299);
        assert_eq!(
            val["next"][0],
            "rewind check --seeds 299 -- race.py::test_race"
        );

        // Verify render_proof_human renders outcomeBreakdown when total_runs() > 0,
        // and compute_verify_recommended_seeds excludes TargetNotReached/EnvironmentFailure.
        let mut tnr_rec = store.read_run_record("pass0001").unwrap().0;
        tnr_rec.run_id = "tnr00001".to_string();
        tnr_rec.target_reached = Some(false);
        let (_, tnr_dir) = store.allocate_run_dir("tnr00001").unwrap();
        store.write_run_record(&tnr_dir, &tnr_rec).unwrap();
        assert_eq!(
            compute_verify_recommended_seeds(&store, Some("race.py::test_race")),
            Some(299)
        );

        let mut proof_with_bd = sample_schedule_proof();
        proof_with_bd.outcome_breakdown = OutcomeBreakdown {
            target_pass: 3,
            target_failure: 1,
            instrumentation_abort: 1,
            environment_failure: 2,
            harness_error: 1,
            target_not_reached: 4,
            step_budget_exhausted: 0,
        };
        let bd_text = render_proof_human(&proof_with_bd, None);
        assert!(
            bd_text.contains("outcomeBreakdown: targetPass=3 targetFailure=1 instrumentationAbort=1 environmentFailure=2 harnessError=1 targetNotReached=4 validRuns=4"),
            "bd_text={bd_text}"
        );
    }

    #[test]
    fn prove_args_parse_network_async_flags_and_build_template_req() {
        use clap::Parser;
        use rewind_core::fault_spec::{FaultAction, FaultBoundary};
        use rewind_core::schema::UnmanagedPolicy;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ProveArgs,
        }

        let parsed = Wrap::try_parse_from([
            "prove",
            "orig0001",
            "--unmanaged",
            "adopt",
            "--executor-descriptors",
            "executors.json",
            "--queue-delay-max-ms",
            "250",
            "--fault-spec",
            "http:api.example.com:/v1/orders:1=stream_reset",
            "--fault-spec",
            "grpc:/pkg.Svc/Call=status_code:UNAVAILABLE",
        ])
        .unwrap();

        assert_eq!(parsed.args.unmanaged, Some(CliUnmanagedPolicy::Adopt));
        assert_eq!(
            parsed.args.executor_descriptors,
            Some(PathBuf::from("executors.json"))
        );
        assert_eq!(parsed.args.queue_delay_max_ms, Some(250));
        assert_eq!(parsed.args.fault_spec.len(), 2);

        let rec = RunRecord {
            format_version: 1,
            run_id: "orig0001".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "com.example.NetTest#testRetry".to_string(),
            command: vec!["java".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 5,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 10,
            virtual_time_ns: 0,
            event_count: 2,
            event_hash: "sha256:ev".to_string(),
            failure: None,
            started_at_utc: "2026-12-11T00:00:00Z".to_string(),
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
            perturbations: PerturbationConfig::default(),
        };

        let tmpl = build_prove_template_req(
            &parsed.args,
            &rec,
            "junit".to_string(),
            "line".to_string(),
        )
        .unwrap()
        .expect("template_req expected when flags are set");
        assert_eq!(
            tmpl.perturbations.unmanaged_policy,
            Some(UnmanagedPolicy::Adopt)
        );
        assert_eq!(
            tmpl.perturbations.executor_descriptors.as_deref(),
            Some("executors.json")
        );
        assert_eq!(tmpl.perturbations.queue_delay_max_ms, Some(250));
        assert_eq!(tmpl.perturbations.fault_specs.len(), 2);
        assert_eq!(tmpl.perturbations.fault_specs[0].boundary, FaultBoundary::Http);
        assert_eq!(
            tmpl.perturbations.fault_specs[0].action,
            FaultAction::StreamReset
        );
        assert_eq!(tmpl.target_kind, "junit");
        assert_eq!(tmpl.preempt_on, "line");

        let default_parsed = Wrap::try_parse_from(["prove", "orig0001"]).unwrap();
        let mut rec = rec;
        rec.set_preempt_on(Some("sync".into()));
        rec.set_target_kind(Some("method".into()));
        rec.perturbations.clock_chaos = true;
        let req =
            build_prove_template_req(&default_parsed.args, &rec, "junit".into(), "line".into())
                .unwrap()
                .unwrap();
        assert_eq!(req.preempt_on, "sync");
        assert_eq!(req.target_kind, "method");
        assert_eq!(req.perturbations, rec.perturbations);
        let explicit =
            Wrap::try_parse_from(["prove", "orig0001", "--preempt-on", "shared-op"]).unwrap();
        let req = build_prove_template_req(&explicit.args, &rec, "junit".into(), "line".into())
            .unwrap()
            .unwrap();
        assert_eq!(req.preempt_on, "shared-op");
    }

    #[test]
    fn prove_args_and_prove_build_args_parse_snapshot_flags() {
        use clap::Parser;
        use rewind_core::snapshot::SnapshotMode;

        #[derive(Parser)]
        struct ProveWrap {
            #[command(flatten)]
            args: ProveArgs,
        }

        #[derive(Parser)]
        struct ProveBuildWrap {
            #[command(flatten)]
            args: ProveBuildArgs,
        }

        for (flag, expected) in [
            ("turbo", SnapshotMode::Turbo),
            ("criu", SnapshotMode::Criu),
            ("vm", SnapshotMode::Vm),
        ] {
            let parsed = ProveWrap::try_parse_from([
                "prove",
                "orig0001",
                "--snapshot-mode",
                flag,
                "--criu-vm",
                "rewind-criu",
                "--snapshot-threshold-steps",
                "128",
            ])
            .unwrap();
            let snap = parsed.args.snapshot.to_run_config();
            assert_eq!(snap.mode, expected);
            assert_eq!(snap.criu_vm.as_deref(), Some("rewind-criu"));
            assert_eq!(snap.threshold_steps, Some(128));

            let build_parsed = ProveBuildWrap::try_parse_from([
                "prove-build",
                "--snapshot-mode",
                flag,
                "--criu-vm",
                "rewind-criu",
                "--snapshot-threshold-steps",
                "128",
                "--",
                "check",
            ])
            .unwrap();
            let build_snap = build_parsed.args.snapshot.to_run_config();
            assert_eq!(build_snap.mode, expected);
            assert_eq!(build_snap.criu_vm.as_deref(), Some("rewind-criu"));
            assert_eq!(build_snap.threshold_steps, Some(128));
        }

        // Also verify ProveArgs forwards snapshot into build_prove_template_req when built.
        let with_tmpl = ProveWrap::try_parse_from([
            "prove",
            "orig0001",
            "--unmanaged",
            "adopt",
            "--snapshot-mode",
            "turbo",
            "--criu-vm",
            "custom-vm",
            "--snapshot-threshold-steps",
            "64",
        ])
        .unwrap();
        let rec = RunRecord {
            format_version: 1,
            run_id: "orig0001".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "com.example.NetTest#testRetry".to_string(),
            command: vec!["java".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 5,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 10,
            virtual_time_ns: 0,
            event_count: 2,
            event_hash: "sha256:ev".to_string(),
            failure: None,
            started_at_utc: "2026-12-11T00:00:00Z".to_string(),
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
            perturbations: PerturbationConfig::default(),
        };
        let tmpl = build_prove_template_req(
            &with_tmpl.args,
            &rec,
            "junit".to_string(),
            "line".to_string(),
        )
        .unwrap()
        .expect("template_req expected");
        assert_eq!(tmpl.snapshot.mode, SnapshotMode::Turbo);
        assert_eq!(tmpl.snapshot.criu_vm.as_deref(), Some("custom-vm"));
        assert_eq!(tmpl.snapshot.threshold_steps, Some(64));

        // Verify --jobs, --no-warm-pool, and --targeted parse cleanly and forward into template_req.
        let pool_parsed = ProveWrap::try_parse_from([
            "prove",
            "orig0001",
            "--unmanaged",
            "adopt",
            "--jobs",
            "4",
            "--no-warm-pool",
        ])
        .unwrap();
        assert_eq!(pool_parsed.args.jobs, Some(4));
        assert!(pool_parsed.args.no_warm_pool);
        let pool_tmpl = build_prove_template_req(
            &pool_parsed.args,
            &rec,
            "junit".to_string(),
            "line".to_string(),
        )
        .unwrap()
        .expect("template_req expected");
        assert!(pool_tmpl.no_warm_pool);

        let targeted_build = ProveBuildWrap::try_parse_from([
            "prove-build",
            "--targeted",
            "--",
            "check",
        ])
        .unwrap();
        assert!(targeted_build.args.targeted);
    }

    #[cfg(unix)]
    #[test]
    fn verify_proof_succeeds_from_self_contained_proof_after_original_run_pruned() {
        use clap::Parser;
        use rewind_core::events::serialize_events;
        use rewind_core::prove::{
            BranchPoint, BranchPointsFile, BRANCH_POINTS_SCHEMA_VERSION,
        };
        use rewind_core::schedule::{DecisionKind, Schedule, ScheduleStep};
        use rewind_core::schema::{
            CanonicalEvent, EventKind, FailureInfo, PerturbationConfig, RuntimeKind,
            StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
        };
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ProveArgs,
        }

        let tmp = tempdir().unwrap();
        let proj = tmp.path();
        let store_dir = proj.join("runs");
        let store = RunStore::new(store_dir.clone());

        let fixed_marker = proj.join("fixed_marker");
        let mock_py = proj.join("mock_py.sh");
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
forced_step=$(sed -n 's/.*"forcedStep": *\([0-9]*\).*/\1/p' "$cfg")
forced_tid=$(sed -n 's/.*"forcedTid": *\([0-9]*\).*/\1/p' "$cfg")
parent_events=$(sed -n 's/.*"parentEventsPath": *"\([^"]*\)".*/\1/p' "$cfg")
parent_sched=$(sed -n 's/.*"parentSchedulePath": *"\([^"]*\)".*/\1/p' "$cfg")
is_fixed=0
if [ -f "{fixed_marker}" ]; then
  is_fixed=1
fi
# Like a real worker: the decision at step 3 is recorded in schedule.bin (record index 2) and in a
# complete branch_points.json, and forcedTid at step 3 is honoured.
write_bp() {{
  echo "{{\"schemaVersion\":\"rewind-branch-points/v1\",\"totalBranchPoints\":1,\"truncated\":false,\"branchPoints\":[{{\"step\":3,\"chosenTid\":$1,\"alternatives\":[$2],\"loc\":\"race.py:8\",\"op\":\"prep\"}}]}}" > "$run_dir/branch_points.json"
}}
if [ "$mode" = "replay" ] && [ -n "$parent_events" ] && [ -f "$parent_events" ]; then
  cp "$parent_events" "$run_dir/events.jsonl"
  if [ -n "$parent_sched" ] && [ -f "$parent_sched" ]; then
    cp "$parent_sched" "$run_dir/schedule.bin"
  fi
  if grep -q '"tid":"T1".*"step":3\|"step":3.*"tid":"T1"' "$run_dir/events.jsonl"; then
    write_bp 1 0
    echo '{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":4000}}' > "$run_dir/.worker_result.json"
    exit 0
  elif [ "$is_fixed" = "1" ]; then
    write_bp 0 1
    echo '{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":4000}}' > "$run_dir/.worker_result.json"
    exit 0
  else
    write_bp 0 1
    echo '{{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":4000,"failure":{{"kind":"assertion","message":"race","step":4,"thread":"T1","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
  fi
fi
first=0
if [ "$forced_step" = "3" ] && [ "$forced_tid" = "1" ]; then
  first=1
fi
if [ "$first" = "0" ] && [ "$is_fixed" = "1" ]; then
  cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}}
{{"step":2,"t":2000,"tid":"T0","kind":"STEP","op":"prep","loc":"race.py:8","res":"","detail":""}}
{{"step":3,"t":3000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:12","res":"shared_x","detail":""}}
{{"step":4,"t":4000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:21","res":"shared_x","detail":""}}
EOF
  printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000" > "$run_dir/schedule.bin"
  write_bp 0 1
  echo '{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":4000}}' > "$run_dir/.worker_result.json"
  exit 0
elif [ "$first" = "1" ]; then
  write_bp 1 0
  cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}}
{{"step":2,"t":2000,"tid":"T0","kind":"STEP","op":"prep","loc":"race.py:8","res":"","detail":""}}
{{"step":3,"t":3000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:21","res":"shared_x","detail":""}}
{{"step":4,"t":4000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:12","res":"shared_x","detail":""}}
EOF
  printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000\000\000" > "$run_dir/schedule.bin"
  echo '{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":4000}}' > "$run_dir/.worker_result.json"
  exit 0
else
  write_bp 0 1
  cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}}
{{"step":2,"t":2000,"tid":"T0","kind":"STEP","op":"prep","loc":"race.py:8","res":"","detail":""}}
{{"step":3,"t":3000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:12","res":"shared_x","detail":""}}
{{"step":4,"t":4000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:21","res":"shared_x","detail":""}}
EOF
  printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000" > "$run_dir/schedule.bin"
  echo '{{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":4000,"failure":{{"kind":"assertion","message":"race","step":4,"thread":"T1","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
  exit 1
fi
"#,
            fixed_marker = fixed_marker.display()
        );
        std::fs::write(&mock_py, script).unwrap();
        let mut perms = std::fs::metadata(&mock_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_py, perms).unwrap();

        let test_file = proj.join("race.py");
        std::fs::write(&test_file, "def test_counter(): pass\n").unwrap();
        let target = format!("{}::test_counter", test_file.display());

        let ev = |step: u64, tid: &str, kind: EventKind, op: &str, loc: &str, res: &str| CanonicalEvent {
            step,
            t: step * 1000,
            tid: tid.to_string(),
            kind,
            op: op.to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: String::new(),
        };
        let events = vec![
            ev(0, "T0", EventKind::RunStart, "start", "", ""),
            ev(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
            ev(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
            ev(3, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            ev(4, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
        ];
        let sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );
        let (_id, fail_dir) = store.allocate_run_dir("orig_cli").unwrap();
        let ev_bytes = serialize_events(&events).unwrap();
        std::fs::write(fail_dir.join("events.jsonl"), &ev_bytes).unwrap();
        sched.write_to_file(&fail_dir.join("schedule.bin")).unwrap();
        let rec = RunRecord {
            format_version: 1,
            run_id: "orig_cli".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: target.clone(),
            command: vec![mock_py.to_string_lossy().into_owned()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 4,
            virtual_time_ns: 4000,
            event_count: events.len() as u64,
            event_hash: rewind_core::events::compute_event_hash(&ev_bytes),
            failure: Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "race".to_string(),
                step: Some(4),
                thread: Some("T1".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            started_at_utc: "2026-12-11T00:00:00Z".to_string(),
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
            perturbations: PerturbationConfig::default(),
        };
        store.write_run_record(&fail_dir, &rec).unwrap();
        let bp_file = BranchPointsFile {
            total_branch_points: None, truncated: None,
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points: vec![BranchPoint {
                step: 3,
                chosen_tid: 0,
                alternatives: vec![1],
                loc: "race.py:12".into(),
                op: "read".into(),
            }],
        };
        std::fs::write(
            fail_dir.join("branch_points.json"),
            serde_json::to_string_pretty(&bp_file).unwrap(),
        )
        .unwrap();

        let proof_path = proj.join("proof.json");
        let prove_args = Wrap::try_parse_from([
            "prove",
            "orig_cli",
            "--store",
            store_dir.to_str().unwrap(),
            "--python",
            mock_py.to_str().unwrap(),
            "--out",
            proof_path.to_str().unwrap(),
            "--no-warm-pool",
        ])
        .unwrap()
        .args;
        let code = handle_prove(&prove_args).unwrap();
        assert_eq!(code, 0);
        let proof_val: Value =
            serde_json::from_str(&std::fs::read_to_string(&proof_path).unwrap()).unwrap();
        assert_eq!(proof_val["replayTarget"], target);
        assert!(proof_val.get("replayConfig").is_some());

        // Delete the entire run store directory so original_run_id, pass_twin, and fail_twin are gone!
        std::fs::remove_dir_all(&store_dir).unwrap();

        // 1) handle_prove --verify before fix -> exit 1 (ProvenCausal, not Fixed)
        let verified_before_path = proj.join("verified_before.json");
        let verify_before_args = Wrap::try_parse_from([
            "prove",
            "--verify",
            proof_path.to_str().unwrap(),
            "--store",
            store_dir.to_str().unwrap(),
            "--python",
            mock_py.to_str().unwrap(),
            "--out",
            verified_before_path.to_str().unwrap(),
        ])
        .unwrap()
        .args;
        let before_code = handle_prove(&verify_before_args).unwrap();
        assert_eq!(before_code, 1);
        let before_proof = CausalProof::read_proof_file(&verified_before_path).unwrap();
        assert_eq!(before_proof.verdict, ProofVerdict::ProvenCausal);

        // 2) Apply fix and re-run handle_prove --verify with no run dirs in store -> exit 0 (Fixed)
        std::fs::write(&fixed_marker, "1").unwrap();
        std::fs::remove_dir_all(&store_dir).unwrap();
        let verified_after_path = proj.join("verified_after.json");
        let verify_after_args = Wrap::try_parse_from([
            "prove",
            "--verify",
            proof_path.to_str().unwrap(),
            "--store",
            store_dir.to_str().unwrap(),
            "--python",
            mock_py.to_str().unwrap(),
            "--out",
            verified_after_path.to_str().unwrap(),
        ])
        .unwrap()
        .args;
        let after_code = handle_prove(&verify_after_args).unwrap();
        assert_eq!(after_code, 0);
        let after_proof = CausalProof::read_proof_file(&verified_after_path).unwrap();
        assert_eq!(after_proof.verdict, ProofVerdict::Fixed);
    }

    #[test]
    fn prove_args_parse_expected_signature_and_signature_file() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ProveArgs,
        }

        let parsed = Wrap::try_parse_from([
            "prove",
            "orig0001",
            "--expected-signature",
            "assert:expected 42",
            "--expected-signature",
            "stack:Counter.inc",
            "--signature-file",
            "sig.txt",
        ])
        .unwrap();

        assert_eq!(
            parsed.args.expected_signature,
            vec!["assert:expected 42", "stack:Counter.inc"]
        );
        assert_eq!(parsed.args.signature_file, Some(PathBuf::from("sig.txt")));
    }

    #[test]
    fn render_proof_human_displays_signature_matched_when_present() {
        let mut proof = sample_schedule_proof();
        assert!(!render_proof_human(&proof, None).contains("signature_matched:"));

        proof.signature_matched = Some(true);
        let txt_true = render_proof_human(&proof, None);
        assert!(
            txt_true.contains("signature_matched: true"),
            "txt_true={txt_true}"
        );

        proof.signature_matched = Some(false);
        let txt_false = render_proof_human(&proof, None);
        assert!(
            txt_false.contains("signature_matched: false"),
            "txt_false={txt_false}"
        );
    }

    #[test]
    fn build_prove_template_req_with_dir_restores_recorded_launch_policy_and_updates_inputs_hash() {
        use clap::Parser;
        use tempfile::tempdir;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ProveArgs,
        }

        let parsed = Wrap::try_parse_from(["prove", "orig0001"]).unwrap();
        let dir = tempdir().unwrap();
        let wc = serde_json::json!({
            "runId": "orig0001",
            "runDir": dir.path().to_string_lossy(),
            "mode": "run",
            "strategy": "pct",
            "seed": 5,
            "depth": 3,
            "maxSteps": 1000,
            "timeoutVirtualNs": 30_000_000_000_u64,
            "forkFromStep": null,
            "parentSchedulePath": null,
            "parentEventsPath": null,
            "target": "com.example.RaceTest#testRace",
            "targetKind": "junit",
            "preemptOn": "line",
            "debug": false,
            "unmanagedBlockMs": 2000,
            "portIsolation": true,
            "portRangeStart": 22000,
            "portRangeEnd": 22063,
            "conflictSites": ["Race.java:42"],
            "pctHorizon": 33,
            "firstConcurrentStep": 2,
            "lastConcurrentStep": 40
        });
        std::fs::write(
            dir.path().join(".worker_config.json"),
            serde_json::to_string_pretty(&wc).unwrap(),
        )
        .unwrap();

        let rec = RunRecord {
            format_version: 1,
            run_id: "orig0001".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21.0.1".to_string(),
            target: "com.example.RaceTest#testRace".to_string(),
            command: vec!["java".to_string()],
            inputs_hash: "sha256:orig".to_string(),
            strategy: StrategyKind::Pct,
            seed: 5,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 40,
            virtual_time_ns: 0,
            event_count: 2,
            event_hash: "sha256:ev".to_string(),
            failure: None,
            started_at_utc: "2026-12-11T00:00:00Z".to_string(),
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
            perturbations: PerturbationConfig::default(),
        };

        let tmpl = build_prove_template_req_with_dir(
            &parsed.args,
            &rec,
            Some(dir.path()),
            "junit".to_string(),
            "line".to_string(),
            Some("sha256:drifted".to_string()),
            Some("21.0.2".to_string()),
        )
        .unwrap()
        .expect("template_req expected");

        assert!(tmpl.port_isolation);
        assert_eq!(tmpl.port_range_base, Some(22000));
        assert_eq!(tmpl.port_range_size, Some(64));
        assert_eq!(tmpl.conflict_sites, vec!["Race.java:42"]);
        assert_eq!(tmpl.pct_horizon, Some(33));
        assert_eq!(tmpl.first_concurrent_step, Some(2));
        assert_eq!(tmpl.last_concurrent_step, Some(40));
        assert_eq!(tmpl.inputs_hash, "sha256:drifted");
        assert_eq!(tmpl.runtime_version, "21.0.2");
    }

    #[test]
    fn prove_args_accept_queue_delay_alias() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ProveArgs,
        }

        let parsed = Wrap::try_parse_from(["prove", "orig0001", "--queue-delay", "250"]).unwrap();
        assert_eq!(parsed.args.queue_delay_max_ms, Some(250));
    }

    #[test]
    fn apply_proof_replay_config_extracts_project_root_and_preserves_recorded_cwd() {
        use rewind_core::prove::ProofReplayConfig;
        use rewind_core::schema::{
            PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
            DEFAULT_VIRTUAL_CPUS,
        };

        assert_eq!(
            extract_project_root_from_command(&[
                "python".into(),
                "-m".into(),
                "rewindpy.fork_server".into(),
                "--project-root".into(),
                "/tmp/proj".into(),
            ]),
            Some(PathBuf::from("/tmp/proj"))
        );
        assert_eq!(
            extract_project_root_from_command(&[
                "python".into(),
                "--project-root=/tmp/proj".into(),
            ]),
            Some(PathBuf::from("/tmp/proj"))
        );
        assert_eq!(
            extract_project_root_from_command(&[
                "python".into(),
                "--cwd".into(),
                "/tmp/proj".into(),
            ]),
            Some(PathBuf::from("/tmp/proj"))
        );
        assert_eq!(
            extract_project_root_from_command(&[
                "python".into(),
                "--cwd".into(),
                "/tmp/other".into(),
                "--project-root".into(),
                "/tmp/proj".into(),
            ]),
            Some(PathBuf::from("/tmp/proj"))
        );

        let make_rec = |command: Vec<String>| RunRecord {
            format_version: 1,
            run_id: "orig0001".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.13.18".to_string(),
            target: "test_sample.py::test_race".to_string(),
            command,
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 4,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:ev".to_string(),
            failure: None,
            started_at_utc: "2026-12-13T00:00:00Z".to_string(),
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
            perturbations: PerturbationConfig::default(),
        };

        let make_replay_cfg = |command: Vec<String>| ProofReplayConfig {
            runtime: RuntimeKind::Python,
            target: "test_sample.py::test_race".to_string(),
            target_kind: "pytest".to_string(),
            preempt_on: "shared-op".to_string(),
            command,
            inputs_hash: "sha256:00".to_string(),
            runtime_version: "3.13.18".to_string(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            wall_timeout_ms: None,
            unmanaged_block_ms: None,
            no_warm_pool: false,
            empty_home: false,
            empty_path: false,
            sufficiency_pass_twin: None,
            sufficiency_fail_twin: None,
        };

        // a) Empty rec.command adopts proof.replay_config.command verbatim.
        let mut proof = sample_schedule_proof();
        let expected_cmd = vec![
            "/tmp/venv/bin/python".to_string(),
            "-m".to_string(),
            "rewindpy.fork_server".to_string(),
            "--project-root".to_string(),
            "/tmp/myproj".to_string(),
        ];
        proof.replay_config = Some(make_replay_cfg(expected_cmd.clone()));
        let mut rec_empty = make_rec(Vec::new());
        apply_proof_replay_config(&mut rec_empty, &proof);
        assert_eq!(rec_empty.command, expected_cmd);

        // b) Non-empty rec.command without --project-root gets --project-root appended from replay_config.
        let mut rec_worker = make_rec(vec![
            "/path/py".to_string(),
            "-m".to_string(),
            "rewindpy.worker".to_string(),
        ]);
        apply_proof_replay_config(&mut rec_worker, &proof);
        assert_eq!(
            rec_worker.command,
            vec![
                "/path/py".to_string(),
                "-m".to_string(),
                "rewindpy.worker".to_string(),
                "--project-root".to_string(),
                "/tmp/myproj".to_string(),
            ]
        );

        // c) End-to-end adapter resolution preserves recorded cwd and python_exe.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            use tempfile::tempdir;

            let tmp = tempdir().unwrap();
            let proj_dir = std::fs::canonicalize(tmp.path()).unwrap();
            let fake_py = proj_dir.join("python");
            std::fs::write(&fake_py, "#!/bin/sh\necho '3.13.18'\necho '1'\n").unwrap();
            let mut perms = std::fs::metadata(&fake_py).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_py, perms).unwrap();
            std::fs::write(proj_dir.join("test_sample.py"), "def test_race(): pass\n").unwrap();

            let mut unix_proof = sample_schedule_proof();
            unix_proof.replay_config = Some(make_replay_cfg(vec![
                fake_py.to_string_lossy().into_owned(),
                "-m".to_string(),
                "rewindpy.fork_server".to_string(),
                "--project-root".to_string(),
                proj_dir.to_string_lossy().into_owned(),
            ]));

            let mut rec = make_rec(Vec::new());
            apply_proof_replay_config(&mut rec, &unix_proof);
            let existing = resolve_adapter_detailed(
                RuntimeChoice::Auto,
                &rec,
                &JvmCliExtra::default(),
                &PythonCliExtra::default(),
            )
            .unwrap();

            let req = RunRequest {
                runtime: RuntimeKind::Python,
                target: rec.target.clone(),
                mode: RunMode::Check,
                strategy: StrategyKind::Pct,
                seed: 7,
                depth: 3,
                max_steps: 1000,
                timeout_virtual_ns: 30_000_000_000,
                debug: false,
                inputs_hash: "sha256:00".to_string(),
                runtime_version: "3.13.18".to_string(),
                unmanaged_block_ms: 2000,
                target_kind: existing.target_kind,
                preempt_on: existing.preempt_on,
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
                wall_timeout_ms: wall_timeout_ms_from_env(),
                forced_step: None,
                forced_tid: None,
                record_branch_points: false,
                port_isolation: false,
                port_range_base: None,
                port_range_size: None,
                netns: false,
                snapshot: Default::default(),
                no_warm_pool: false,
            };
            let run_dir = proj_dir.join("run");
            let cfg_path = run_dir.join(".worker_config.json");
            let cmd = existing.adapter.build_command(&req, &run_dir, &cfg_path).unwrap();
            assert_eq!(cmd.cwd, Some(proj_dir));
            assert_eq!(cmd.program, fake_py.to_string_lossy());
        }

        // d) apply_proof_replay_config and build_prove_template_req_with_dir preserve
        // pct_horizon, conflict_sites, first_concurrent_step, and last_concurrent_step.
        let mut cal_proof = sample_schedule_proof();
        let mut rc = make_replay_cfg(Vec::new());
        rc.pct_horizon = Some(64);
        rc.conflict_sites = vec!["race.py:12".to_string(), "race.py:21".to_string()];
        rc.first_concurrent_step = Some(3);
        rc.last_concurrent_step = Some(48);
        cal_proof.replay_config = Some(rc);

        let mut rec_cal = make_rec(Vec::new());
        apply_proof_replay_config(&mut rec_cal, &cal_proof);
        assert_eq!(rec_cal.perturbations.calibration.pct_horizon, Some(64));
        assert_eq!(rec_cal.perturbations.calibration.first_concurrent_step, Some(3));
        assert_eq!(rec_cal.perturbations.calibration.last_concurrent_step, Some(48));

        let synth_cal = cal_proof.synthesize_run_record().unwrap();
        assert_eq!(synth_cal.perturbations.calibration.pct_horizon, Some(64));
        assert_eq!(synth_cal.perturbations.calibration.first_concurrent_step, Some(3));
        assert_eq!(synth_cal.perturbations.calibration.last_concurrent_step, Some(48));

        let tmp_wc = tempfile::tempdir().unwrap();
        let wc_dir = tmp_wc.path();
        let wc = rewind_core::schema::WorkerConfig {
            run_id: rec_cal.run_id.clone(),
            run_dir: wc_dir.to_string_lossy().into_owned(),
            mode: "run".to_string(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            fork_from_step: None,
            parent_schedule_path: None,
            parent_events_path: None,
            target: rec_cal.target.clone(),
            target_kind: "pytest".to_string(),
            preempt_on: "shared-op".to_string(),
            debug: false,
            unmanaged_block_ms: 2000,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            clock_chaos: false,
            clock_epoch: None,
            clock_epoch_preset: None,
            listdir_shuffle: false,
            hermetic_fs: false,
            fail_on_unhermetic_fs: false,
            scrub_env: false,
            gc_chaos: false,
            test_order_seed: None,
            check_state_leak: false,
            detect_subprocess: false,
            detect_lock_cycles: false,
            detect_races: false,
            check_resource_leaks: false,
            cancel_chaos: false,
            seed_entropy: false,
            spurious_wakeups: false,
            stale_reads: false,
            timeout_chaos: false,
            interrupt_chaos: false,
            collection_shuffle: false,
            check_static_mutation: false,
            detect_port_leaks: false,
            detect_check_then_act: false,
            detect_fragile_asserts: false,
            shuffle_classpath: false,
            step_cost_ns: None,
            sleep_jitter_pct: None,
            fail_on_unmanaged: false,
            unmanaged_policy: None,
            executor_descriptors: None,
            queue_delay_max_ms: None,
            fault_specs: Vec::new(),
            sql_row_shuffle: false,
            detect_fs_case_mismatch: false,
            check_obstruction_freedom: false,
            tz_chaos: false,
            locale_chaos: false,
            fs_chaos: false,
            dns_chaos: false,
            net_record: false,
            net_replay: false,
            propagate_children: false,
            port_isolation: false,
            port_range_start: None,
            port_range_end: None,
            pass_fast: false,
            first_concurrent_step: Some(5),
            last_concurrent_step: Some(72),
            pct_horizon: Some(80),
            conflict_sites: vec!["race.py:12".to_string(), "race.py:21".to_string()],
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            turbo_prefix_until_step: None,
            protocol_version: None,
        };
        std::fs::write(
            wc_dir.join(".worker_config.json"),
            serde_json::to_string_pretty(&wc).unwrap(),
        )
        .unwrap();
        let prove_args = ProveArgs {
            run_id: Some(rec_cal.run_id.clone()),
            store: None,
            mode: ProveModeArg::Auto,
            max_probes: 16,
            out: None,
            json: false,
            deciding_step: None,
            verify: None,
            expected_signature: Vec::new(),
            signature_file: None,
            runtime: RuntimeChoice::Auto,
            jvm: JvmCliExtra::default(),
            python: ProvePythonArgs {
                python: None,
                venv: None,
                runner: rewindpy_cli::project::RunnerMode::Auto,
                preempt_on: None,
            },
            unmanaged: None,
            executor_descriptors: None,
            queue_delay_max_ms: None,
            fault_spec: Vec::new(),
            jobs: None,
            no_warm_pool: false,
            snapshot: SnapshotCliArgs::default(),
        };
        let tmpl_req = build_prove_template_req_with_dir(
            &prove_args,
            &rec_cal,
            Some(wc_dir),
            "pytest".to_string(),
            "shared-op".to_string(),
            None,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(tmpl_req.pct_horizon, Some(80));
        assert_eq!(tmpl_req.first_concurrent_step, Some(5));
        assert_eq!(tmpl_req.last_concurrent_step, Some(72));
        assert_eq!(
            tmpl_req.conflict_sites,
            vec!["race.py:12".to_string(), "race.py:21".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn f05_handle_prove_verify_preserves_custom_proof_inside_cleaned_build_dir() {
        use clap::Parser;
        use rewind_core::prove::{BuildCausalEvidence, ProofVerification, PROOF_SCHEMA_VERSION};
        use std::collections::BTreeMap;
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        #[derive(Parser)]
        struct WrapProve {
            #[command(flatten)]
            args: ProveArgs,
        }

        let dir = tempdir().unwrap();
        let proj = dir.path();
        std::fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"f05-cli\"\n")
            .unwrap();
        std::fs::write(proj.join("build.gradle.kts"), "// root\n").unwrap();
        let gradlew = proj.join("gradlew");
        std::fs::write(
            &gradlew,
            r#"#!/usr/bin/env bash
set -euo pipefail
order=$(python3 -c '
import struct
with open(".rewind/active-task-order.bin", "rb") as f:
    d = f.read()
n = struct.unpack("<I", d[24:28])[0]
p = 28
out = []
for _ in range(n):
    l = struct.unpack("<I", d[p:p+4])[0]; p += 4
    out.append(d[p:p+l].decode()); p += l
print("\n".join(out))
')
mkdir -p build/reports/rewind
printf '# rewind\n%s\n' "$order" > build/reports/rewind/task-order.txt
printf 'deterministic-ok\n' > build/out.txt
exit 0
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&gradlew, perms).unwrap();

        let custom_proof_path = proj.join("build/custom-dir/my-proof.json");
        let proof = CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::ProvenBuildCausal,
            cause_kind: "single_adjacent_task_swap".to_string(),
            common_prefix_steps: 0,
            minimal_diff_size: 1,
            pivot: None,
            flipped_order: None,
            minimal_events_diff: Vec::new(),
            pass_twin: None,
            fail_twin: None,
            necessity_proven: true,
            sufficiency_proven: true,
            verification: ProofVerification::default(),
            explanation: "test".to_string(),
            original_run_id: None,
            target: Some(":a :b".to_string()),
            seed: None,
            factor: None,
            build_evidence: Some(BuildCausalEvidence {
                project_dir: proj.to_string_lossy().into_owned(),
                tasks: vec![":a".into(), ":b".into()],
                pass_order: vec![":a".into(), ":b".into()],
                fail_order: vec![":b".into(), ":a".into()],
                swapped_pair: (":a".into(), ":b".into()),
                pass_output_hashes: BTreeMap::from([(
                    "build/out.txt".to_string(),
                    "sha256:aaa".to_string(),
                )]),
                ..Default::default()
            }),
            probes_executed: 2,
            outcome_breakdown: Default::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        };
        proof.write_proof_file(&custom_proof_path).unwrap();

        let parsed = WrapProve::try_parse_from([
            "prove",
            "--verify",
            custom_proof_path.to_str().unwrap(),
            "--json",
        ])
        .unwrap();
        let rc = handle_prove(&parsed.args).unwrap();
        assert_eq!(rc, 0);
        assert!(
            custom_proof_path.is_file(),
            "handle_prove --verify must preserve custom input proof inside build/"
        );
        assert_eq!(CausalProof::read_proof_file(&custom_proof_path).unwrap(), proof);
    }

    #[test]
    fn carbon_i01_apply_proof_replay_config_handles_netns_wrapper_and_verify_returns_inconclusive_without_config() {
        use clap::Parser;
        use tempfile::tempdir;

        #[derive(Parser)]
        struct WrapProve {
            #[command(flatten)]
            args: ProveArgs,
        }

        // 1) Stripping netns `unshare -rn sh -c ... _` lets apply_proof_replay_config recover
        //    --project-root, target_kind, preempt_on, and isolation settings cleanly.
        let mut proof = sample_schedule_proof();
        let dir = tempdir().unwrap();
        let proj = std::fs::canonicalize(dir.path()).unwrap();
        let py_exe = proj.join("python");
        std::fs::write(&py_exe, "#!/bin/sh\necho 3.13.18\necho 1\n").unwrap();
        proof.replay_config = Some(ProofReplayConfig {
            runtime: RuntimeKind::Python,
            target: "app.py".to_string(),
            target_kind: "script".to_string(),
            preempt_on: "line".to_string(),
            command: vec![
                "unshare".into(),
                "-rn".into(),
                "sh".into(),
                "-c".into(),
                "exec \"$@\"".into(),
                "_".into(),
                py_exe.to_string_lossy().into_owned(),
                "-m".into(),
                "rewindpy.fork_server".into(),
                "--project-root".into(),
                proj.to_string_lossy().into_owned(),
            ],
            inputs_hash: "sha256:00".to_string(),
            runtime_version: "3.13.18".to_string(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            port_isolation: true,
            port_range_base: Some(23_000),
            port_range_size: Some(16),
            netns: true,
            wall_timeout_ms: Some(45_000),
            unmanaged_block_ms: Some(3_500),
            no_warm_pool: true,
            empty_home: false,
            empty_path: false,
            sufficiency_pass_twin: None,
            sufficiency_fail_twin: None,
        });

        let mut rec = RunRecord {
            format_version: 1,
            run_id: "rec01".into(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.13.18".into(),
            target: "app.py".into(),
            command: vec![
                "unshare".into(),
                "-rn".into(),
                "sh".into(),
                "-c".into(),
                "exec \"$@\"".into(),
                "_".into(),
                "/missing/python".into(),
            ],
            inputs_hash: "sha256:00".into(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 4,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: "sha256:ev".into(),
            failure: None,
            started_at_utc: String::new(),
            duration_ms: 0,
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
            perturbations: PerturbationConfig::default(),
        };

        apply_proof_replay_config(&mut rec, &proof);
        assert_eq!(rec.target_kind(), Some("script"));
        assert_eq!(rec.preempt_on(), Some("line"));
        assert_eq!(
            extract_project_root_from_command(&rec.command).as_deref(),
            Some(proj.as_path())
        );

        let prove_args = WrapProve::try_parse_from(["prove", "rec01"]).unwrap().args;
        let mut tmpl_req = build_prove_template_req_with_dir(
            &prove_args,
            &rec,
            None,
            "pytest".to_string(),
            "shared-op".to_string(),
            None,
            None,
        )
        .unwrap()
        .unwrap();
        overlay_proof_replay_config_on_request(&mut tmpl_req, proof.replay_config.as_ref().unwrap());
        assert_eq!(tmpl_req.target_kind, "script");
        assert_eq!(tmpl_req.preempt_on, "line");
        assert!(tmpl_req.port_isolation);
        assert_eq!(tmpl_req.port_range_base, Some(23_000));
        assert_eq!(tmpl_req.port_range_size, Some(16));
        assert!(tmpl_req.netns);
        assert!(tmpl_req.no_warm_pool);
        assert_eq!(tmpl_req.wall_timeout_ms, 45_000);
        assert_eq!(tmpl_req.unmanaged_block_ms, 3_500);

        // 2) handle_prove --verify on a proof with neither store runs nor replayConfig emits
        //    verdict=INCONCLUSIVE + verification_policy_unreconstructible (exit 1) cleanly.
        let bare_proof_path = proj.join("bare_proof.json");
        let out_path = proj.join("verified_bare.json");
        let missing_store = proj.join("missing_store");
        sample_schedule_proof().write_proof_file(&bare_proof_path).unwrap();
        let verify_bare = WrapProve::try_parse_from([
            "prove",
            "--verify",
            bare_proof_path.to_str().unwrap(),
            "--store",
            missing_store.to_str().unwrap(),
            "--out",
            out_path.to_str().unwrap(),
            "--json",
        ])
        .unwrap()
        .args;
        let rc = handle_prove(&verify_bare).unwrap();
        assert_eq!(rc, 1);
        let verified = CausalProof::read_proof_file(&out_path).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::Inconclusive);
        assert_eq!(verified.cause_kind, "verification_policy_unreconstructible");
    }

    #[cfg(unix)]
    #[test]
    fn k_rust_01_handle_prove_verify_ignores_colliding_store_record_with_wrong_target() {
        use clap::Parser;
        use rewind_core::events::serialize_events;
        use rewind_core::prove::{
            BranchPoint, BranchPointsFile, BRANCH_POINTS_SCHEMA_VERSION,
        };
        use rewind_core::schedule::{DecisionKind, Schedule, ScheduleStep};
        use rewind_core::schema::{CanonicalEvent, EventKind, FailureInfo};
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ProveArgs,
        }

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let store_dir = proj.join("runs");
        let store = RunStore::new(store_dir.clone());
        let mock_py = proj.join("mock_python.sh");
        let script = r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then
  echo "Python 3.12.0"
  exit 0
fi
if [ "${1:-}" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
target=$(sed -n 's/.*"target": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
forced_step=$(sed -n 's/.*"forcedStep": *\([0-9]*\).*/\1/p' "$cfg")
forced_tid=$(sed -n 's/.*"forcedTid": *\([0-9]*\).*/\1/p' "$cfg")
parent_events=$(sed -n 's/.*"parentEventsPath": *"\([^"]*\)".*/\1/p' "$cfg")
parent_sched=$(sed -n 's/.*"parentSchedulePath": *"\([^"]*\)".*/\1/p' "$cfg")
write_bp() {
  echo "{\"schemaVersion\":\"rewind-branch-points/v1\",\"totalBranchPoints\":1,\"truncated\":false,\"branchPoints\":[{\"step\":3,\"chosenTid\":$1,\"alternatives\":[$2],\"loc\":\"race.py:8\",\"op\":\"prep\"}]}" > "$run_dir/branch_points.json"
}
if [ "$target" != "${EXPECTED_TARGET:-}" ]; then
  write_bp 1 0
  echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
  printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000" > "$run_dir/schedule.bin"
  echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":100}' > "$run_dir/.worker_result.json"
  exit 0
fi
if [ "$mode" = "replay" ] && [ -n "$parent_events" ] && [ -f "$parent_events" ]; then
  cp "$parent_events" "$run_dir/events.jsonl"
  [ -n "$parent_sched" ] && [ -f "$parent_sched" ] && cp "$parent_sched" "$run_dir/schedule.bin"
  if grep -q '"tid":"T1".*"step":3\|"step":3.*"tid":"T1"' "$run_dir/events.jsonl"; then
    write_bp 1 0
    echo '{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":4000}' > "$run_dir/.worker_result.json"
    exit 0
  fi
  write_bp 0 1
  echo '{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":4000,"failure":{"kind":"assertion","message":"race","step":4,"thread":"T1"}}' > "$run_dir/.worker_result.json"
  exit 1
fi
if [ "$forced_step" = "3" ] && [ "$forced_tid" = "1" ]; then
  write_bp 1 0
  cat > "$run_dir/events.jsonl" <<'EOF'
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}
{"step":2,"t":2000,"tid":"T0","kind":"STEP","op":"prep","loc":"race.py:8","res":"","detail":""}
{"step":3,"t":3000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:21","res":"shared_x","detail":""}
{"step":4,"t":4000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:12","res":"shared_x","detail":""}
EOF
  printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000\000\000" > "$run_dir/schedule.bin"
  echo '{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":4000}' > "$run_dir/.worker_result.json"
  exit 0
fi
write_bp 0 1
cat > "$run_dir/events.jsonl" <<'EOF'
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}
{"step":2,"t":2000,"tid":"T0","kind":"STEP","op":"prep","loc":"race.py:8","res":"","detail":""}
{"step":3,"t":3000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:12","res":"shared_x","detail":""}
{"step":4,"t":4000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:21","res":"shared_x","detail":""}
EOF
printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000" > "$run_dir/schedule.bin"
echo '{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":4000,"failure":{"kind":"assertion","message":"race","step":4,"thread":"T1"}}' > "$run_dir/.worker_result.json"
exit 1
"#;
        let test_file = proj.join("race.py");
        std::fs::write(&test_file, "def test_counter(): pass\n").unwrap();
        let target = format!("{}::test_counter", test_file.display());
        let wrapped_script = script.replacen(
            "EXPECTED_TARGET:-",
            &format!("EXPECTED_TARGET:-{target}"),
            1,
        );
        std::fs::write(&mock_py, wrapped_script).unwrap();
        let mut perms = std::fs::metadata(&mock_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_py, perms).unwrap();

        let ev = |step: u64, tid: &str, kind: EventKind, op: &str, loc: &str, res: &str| CanonicalEvent {
            step,
            t: step * 1000,
            tid: tid.to_string(),
            kind,
            op: op.to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: String::new(),
        };
        let events = vec![
            ev(0, "T0", EventKind::RunStart, "start", "", ""),
            ev(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
            ev(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
            ev(3, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            ev(4, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
        ];
        let sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );
        let (_id, fail_dir) = store.allocate_run_dir("orig_k01").unwrap();
        let ev_bytes = serialize_events(&events).unwrap();
        std::fs::write(fail_dir.join("events.jsonl"), &ev_bytes).unwrap();
        sched.write_to_file(&fail_dir.join("schedule.bin")).unwrap();
        let rec = RunRecord {
            format_version: 1,
            run_id: "orig_k01".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: target.clone(),
            command: vec![mock_py.to_string_lossy().into_owned()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 4,
            virtual_time_ns: 4000,
            event_count: events.len() as u64,
            event_hash: rewind_core::events::compute_event_hash(&ev_bytes),
            failure: Some(FailureInfo {
                kind: "assertion".to_string(),
                message: "race".to_string(),
                step: Some(4),
                thread: Some("T1".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            started_at_utc: "2026-12-11T00:00:00Z".to_string(),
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
            perturbations: PerturbationConfig::default(),
        };
        store.write_run_record(&fail_dir, &rec).unwrap();
        let bp_file = BranchPointsFile {
            total_branch_points: None,
            truncated: None,
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points: vec![BranchPoint {
                step: 3,
                chosen_tid: 0,
                alternatives: vec![1],
                loc: "race.py:12".into(),
                op: "read".into(),
            }],
        };
        std::fs::write(
            fail_dir.join("branch_points.json"),
            serde_json::to_string_pretty(&bp_file).unwrap(),
        )
        .unwrap();

        let proof_path = proj.join("proof.json");
        let prove_args = Wrap::try_parse_from([
            "prove",
            "orig_k01",
            "--store",
            store_dir.to_str().unwrap(),
            "--python",
            mock_py.to_str().unwrap(),
            "--out",
            proof_path.to_str().unwrap(),
            "--no-warm-pool",
        ])
        .unwrap()
        .args;
        assert_eq!(handle_prove(&prove_args).unwrap(), 0);
        let proof = CausalProof::read_proof_file(&proof_path).unwrap();
        assert_eq!(proof.verdict, ProofVerdict::ProvenCausal);

        // Build a DIFFERENT colliding store where EVERY proof ID exists as a PASSING check for an
        // unrelated target (`other.py::test_always_pass`).
        let other_file = proj.join("other.py");
        std::fs::write(&other_file, "def test_always_pass(): pass\n").unwrap();
        let other_target = format!("{}::test_always_pass", other_file.display());
        let poison_store_dir = proj.join("poison_runs");
        let poison_store = RunStore::new(poison_store_dir.clone());
        let pass_ev = vec![ev(0, "T0", EventKind::RunStart, "start", "", "")];
        let pass_ev_bytes = serialize_events(&pass_ev).unwrap();
        let pass_sched = Schedule::new(0, Vec::new());
        for id in [
            Some("orig_k01"),
            proof.pass_twin.as_ref().map(|t| t.run_id.as_str()),
            proof.fail_twin.as_ref().map(|t| t.run_id.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            let (_id, dir_p) = poison_store.allocate_run_dir(id).unwrap();
            std::fs::write(dir_p.join("events.jsonl"), &pass_ev_bytes).unwrap();
            pass_sched.write_to_file(&dir_p.join("schedule.bin")).unwrap();
            let mut colliding = rec.clone();
            colliding.run_id = id.to_string();
            colliding.target = other_target.clone();
            colliding.status = RunStatus::Pass;
            colliding.exit_code = 0;
            colliding.steps = 1;
            colliding.failure = None;
            poison_store.write_run_record(&dir_p, &colliding).unwrap();
        }

        let verified_path = proj.join("verified_colliding.json");
        let verify_args = Wrap::try_parse_from([
            "prove",
            "--verify",
            proof_path.to_str().unwrap(),
            "--store",
            poison_store_dir.to_str().unwrap(),
            "--python",
            mock_py.to_str().unwrap(),
            "--out",
            verified_path.to_str().unwrap(),
        ])
        .unwrap()
        .args;
        let rc = handle_prove(&verify_args).unwrap();
        assert_eq!(rc, 1, "unchanged buggy target must NOT return exit 0 FIXED");
        let verified = CausalProof::read_proof_file(&verified_path).unwrap();
        assert_eq!(
            verified.verdict,
            ProofVerdict::ProvenCausal,
            "colliding run in poison_runs must be rejected in favor of proof replayConfig: {verified:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn l_rust_01_and_08_handle_prove_verify_preserves_twin_replay_failure_and_restores_launch_policy() {
        use clap::Parser;
        use rewind_core::events::serialize_events;
        use rewind_core::prove::{
            BranchPoint, BranchPointsFile, BRANCH_POINTS_SCHEMA_VERSION,
        };
        use rewind_core::runner::{execute_single_run_detailed, LAUNCH_POLICY_FILENAME};
        use rewind_core::schedule::{DecisionKind, Schedule, ScheduleStep};
        use rewind_core::schema::{CanonicalEvent, EventKind, FailureInfo};
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ProveArgs,
        }

        let dir = tempdir().unwrap();
        let proj = dir.path();
        let store_dir = proj.join("runs");
        let store = RunStore::new(store_dir.clone());
        let seen_log = proj.join("seen_cfg.log");
        let mock_py = proj.join("mock_python_replay_only.sh");
        let script = format!(
            r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "--version" ]; then
  echo "Python 3.12.0"
  exit 0
fi
if [ "${{1:-}}" = "-c" ]; then
  echo "3.12.0"
  echo "1"
  exit 0
fi
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
forced_step=$(sed -n 's/.*"forcedStep": *\([0-9]*\).*/\1/p' "$cfg")
forced_tid=$(sed -n 's/.*"forcedTid": *\([0-9]*\).*/\1/p' "$cfg")
parent_events=$(sed -n 's/.*"parentEventsPath": *"\([^"]*\)".*/\1/p' "$cfg")
parent_sched=$(sed -n 's/.*"parentSchedulePath": *"\([^"]*\)".*/\1/p' "$cfg")
ub=$(sed -n 's/.*"unmanagedBlockMs": *\([0-9]*\).*/\1/p' "$cfg")
pi=$(sed -n 's/.*"portIsolation": *\([a-z]*\).*/\1/p' "$cfg")
pstart=$(sed -n 's/.*"portRangeStart": *\([0-9]*\).*/\1/p' "$cfg")
echo "mode=$mode ub=$ub pi=$pi pstart=$pstart" >> "{seen_log}"
write_bp() {{
  echo "{{\"schemaVersion\":\"rewind-branch-points/v1\",\"totalBranchPoints\":1,\"truncated\":false,\"branchPoints\":[{{\"step\":3,\"chosenTid\":$1,\"alternatives\":[$2],\"loc\":\"race.py:8\",\"op\":\"prep\"}}]}}" > "$run_dir/branch_points.json"
}}
if [ "$mode" = "replay" ] && [ -n "$parent_events" ] && [ -f "$parent_events" ]; then
  cp "$parent_events" "$run_dir/events.jsonl"
  [ -n "$parent_sched" ] && [ -f "$parent_sched" ] && cp "$parent_sched" "$run_dir/schedule.bin"
  if grep -q '"tid":"T1".*"step":3\|"step":3.*"tid":"T1"' "$run_dir/events.jsonl"; then
    # passTwin replay hits the bug with matching event_hash (non-equivalent failure, not FIXED!).
    write_bp 1 0
    echo '{{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":4000,"failure":{{"kind":"assertion","message":"race","step":4,"thread":"T1"}}}}' > "$run_dir/.worker_result.json"
    exit 1
  fi
  echo '{{"step":99,"t":5000,"tid":"T1","kind":"STEP","op":"extra","loc":"race.py:25","res":"","detail":""}}' >> "$run_dir/events.jsonl"
  write_bp 0 1
  echo '{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":4000}}' > "$run_dir/.worker_result.json"
  exit 0
fi
if [ "$forced_step" = "3" ] && [ "$forced_tid" = "1" ]; then
  write_bp 1 0
  cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}}
{{"step":2,"t":2000,"tid":"T0","kind":"STEP","op":"prep","loc":"race.py:8","res":"","detail":""}}
{{"step":3,"t":3000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:21","res":"shared_x","detail":""}}
{{"step":4,"t":4000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:12","res":"shared_x","detail":""}}
EOF
  printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000\000\000" > "$run_dir/schedule.bin"
  echo '{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":4000}}' > "$run_dir/.worker_result.json"
  exit 0
fi
# Fresh non-replay unforced runs pass after an unrelated refactor (so only fail-twin replay reproduced).
if [ "$mode" != "replay" ] && [ -f "{proj_flag}" ]; then
  write_bp 1 0
  cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}}
{{"step":2,"t":2000,"tid":"T0","kind":"STEP","op":"prep","loc":"race.py:8","res":"","detail":""}}
{{"step":3,"t":3000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:21","res":"shared_x","detail":""}}
{{"step":4,"t":4000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:12","res":"shared_x","detail":""}}
EOF
  printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000\000\000" > "$run_dir/schedule.bin"
  echo '{{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":4000}}' > "$run_dir/.worker_result.json"
  exit 0
fi
write_bp 0 1
cat > "$run_dir/events.jsonl" <<'EOF'
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}
{{"step":1,"t":1000,"tid":"T0","kind":"THREAD_CREATE","op":"thread.start","loc":"race.py:5","res":"T1","detail":""}}
{{"step":2,"t":2000,"tid":"T0","kind":"STEP","op":"prep","loc":"race.py:8","res":"","detail":""}}
{{"step":3,"t":3000,"tid":"T0","kind":"MEM_READ","op":"read","loc":"race.py:12","res":"shared_x","detail":""}}
{{"step":4,"t":4000,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"race.py:21","res":"shared_x","detail":""}}
EOF
printf "RWND\001\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\000\001\000" > "$run_dir/schedule.bin"
echo '{{"status":"fail","exitCode":1,"steps":4,"virtualTimeNs":4000,"failure":{{"kind":"assertion","message":"race","step":4,"thread":"T1"}}}}' > "$run_dir/.worker_result.json"
exit 1
"#,
            seen_log = seen_log.display(),
            proj_flag = proj.join("fresh_passes").display()
        );
        std::fs::write(&mock_py, script).unwrap();
        let mut perms = std::fs::metadata(&mock_py).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_py, perms).unwrap();

        let test_file = proj.join("race.py");
        std::fs::write(&test_file, "def test_counter(): pass\n").unwrap();
        let target = format!("{}::test_counter", test_file.display());

        // Seed initial run using execute_single_run_detailed with custom unmanaged_block_ms + port_isolation
        // so `.worker_config.json` is deleted while `launch_policy.json` remains on disk.
        let ev = |step: u64, tid: &str, kind: EventKind, op: &str, loc: &str, res: &str| CanonicalEvent {
            step,
            t: step * 1000,
            tid: tid.to_string(),
            kind,
            op: op.to_string(),
            loc: loc.to_string(),
            res: res.to_string(),
            detail: String::new(),
        };
        let events = vec![
            ev(0, "T0", EventKind::RunStart, "start", "", ""),
            ev(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
            ev(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
            ev(3, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
            ev(4, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
        ];
        let sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );

        struct MockAdapter {
            mock_py: PathBuf,
        }
        impl WorkerAdapter for MockAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                Ok(WorkerCommand {
                    program: self.mock_py.to_string_lossy().into_owned(),
                    args: Vec::new(),
                    env: vec![(
                        "REWIND_CONFIG".to_string(),
                        config_path.to_string_lossy().into_owned(),
                    )],
                    cwd: None,
                })
            }
        }
        let seed_req = RunRequest {
            runtime: RuntimeKind::Python,
            target: target.clone(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:00".to_string(),
            runtime_version: "3.12.0".to_string(),
            unmanaged_block_ms: 4242,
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
            no_cache: true,
            wall_timeout_ms: 10_000,
            forced_step: None,
            forced_tid: None,
            record_branch_points: true,
            port_isolation: true,
            port_range_base: Some(26_400),
            port_range_size: Some(32),
            netns: false,
            snapshot: Default::default(),
            no_warm_pool: true,
        };
        let seed_out = execute_single_run_detailed(
            &store,
            &MockAdapter {
                mock_py: mock_py.clone(),
            },
            &seed_req,
        )
        .unwrap();
        let orig_dir = store_dir.join(&seed_out.record.run_id);
        assert!(!orig_dir.join(".worker_config.json").exists());
        assert!(orig_dir.join(LAUNCH_POLICY_FILENAME).is_file());
        // Overwrite command cleanly so PythonBackend discovers mock_py when verifying.
        let mut orig_rec = seed_out.record.clone();
        orig_rec.command = vec![mock_py.to_string_lossy().into_owned()];
        let ev_bytes = serialize_events(&events).unwrap();
        std::fs::write(orig_dir.join("events.jsonl"), &ev_bytes).unwrap();
        orig_rec.event_hash = rewind_core::events::compute_event_hash(&ev_bytes);
        orig_rec.event_count = events.len() as u64;
        orig_rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "race".to_string(),
            step: Some(4),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        sched.write_to_file(&orig_dir.join("schedule.bin")).unwrap();
        let bp_file = BranchPointsFile {
            total_branch_points: Some(1),
            truncated: Some(false),
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points: vec![BranchPoint {
                step: 3,
                chosen_tid: 0,
                alternatives: vec![1],
                loc: "race.py:12".into(),
                op: "read".into(),
            }],
        };
        std::fs::write(
            orig_dir.join("branch_points.json"),
            serde_json::to_string_pretty(&bp_file).unwrap(),
        )
        .unwrap();

        let proof_path = proj.join("proof.json");
        let prove_args = Wrap::try_parse_from([
            "prove",
            &orig_rec.run_id,
            "--store",
            store_dir.to_str().unwrap(),
            "--python",
            mock_py.to_str().unwrap(),
            "--out",
            proof_path.to_str().unwrap(),
            "--no-warm-pool",
        ])
        .unwrap()
        .args;

        // Recompute real inputs_hash via PythonBackend so validate_stored_record_against_proof matches.
        let py_ctx = PythonBackend {
            extra: PythonCliExtra {
                python: Some(mock_py.clone()),
                runner: rewindpy_cli::project::RunnerMode::Pytest,
                preempt_on: Some(rewindpy_cli::project::PreemptOn::Line),
                ..Default::default()
            },
        }
        .resolve_for_existing_detailed(&orig_rec)
        .unwrap();
        if let Some(h) = py_ctx.inputs_hash {
            orig_rec.inputs_hash = h;
        }
        store.write_run_record(&orig_dir, &orig_rec).unwrap();

        // Also seed a matching pass_twin run directory in the store so validate_stored_record_against_proof accepts both twins.
        let pass_events = vec![
            ev(0, "T0", EventKind::RunStart, "start", "", ""),
            ev(1, "T0", EventKind::ThreadCreate, "thread.start", "race.py:5", "T1"),
            ev(2, "T0", EventKind::Step, "prep", "race.py:8", ""),
            ev(3, "T1", EventKind::MemWrite, "write", "race.py:21", "shared_x"),
            ev(4, "T0", EventKind::MemRead, "read", "race.py:12", "shared_x"),
        ];
        let pass_sched = Schedule::new(
            7,
            vec![
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 1, kind: DecisionKind::Run, clock_advance_ns: None },
                ScheduleStep { thread_id: 0, kind: DecisionKind::Run, clock_advance_ns: None },
            ],
        );
        let pass_ev_bytes = serialize_events(&pass_events).unwrap();
        let (_pid, pass_dir) = store.allocate_run_dir("pass_l01").unwrap();
        std::fs::write(pass_dir.join("events.jsonl"), &pass_ev_bytes).unwrap();
        pass_sched.write_to_file(&pass_dir.join("schedule.bin")).unwrap();
        let pass_bp_file = BranchPointsFile {
            total_branch_points: Some(1),
            truncated: Some(false),
            schema_version: BRANCH_POINTS_SCHEMA_VERSION.to_string(),
            points: vec![BranchPoint {
                step: 3,
                chosen_tid: 1,
                alternatives: vec![0],
                loc: "race.py:12".into(),
                op: "read".into(),
            }],
        };
        std::fs::write(
            pass_dir.join("branch_points.json"),
            serde_json::to_string_pretty(&pass_bp_file).unwrap(),
        )
        .unwrap();
        let mut pass_rec = orig_rec.clone();
        pass_rec.run_id = "pass_l01".to_string();
        pass_rec.status = RunStatus::Pass;
        pass_rec.exit_code = 0;
        pass_rec.failure = None;
        pass_rec.event_hash = rewind_core::events::compute_event_hash(&pass_ev_bytes);
        pass_rec.event_count = pass_events.len() as u64;
        store.write_run_record(&pass_dir, &pass_rec).unwrap();

        // Build ProvenCausal proof pointing to orig_rec + twins in store, with replayConfig
        // restored from launch_policy.json (L-RUST-08), then enable fresh_passes marker so ONLY
        // twin replay reproduces the failure cleanly!
        let tmpl = build_prove_template_req_with_dir(
            &prove_args,
            &orig_rec,
            Some(&orig_dir),
            "pytest".to_string(),
            "line".to_string(),
            Some(orig_rec.inputs_hash.clone()),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(tmpl.unmanaged_block_ms, 4242);
        assert!(tmpl.port_isolation);
        assert_eq!(tmpl.port_range_base, Some(26_400));
        assert_eq!(tmpl.port_range_size, Some(32));

        let mut proven = sample_schedule_proof();
        proven.original_run_id = Some(orig_rec.run_id.clone());
        proven.target = Some(target.clone());
        proven.replay_target = Some(target);
        proven.pivot.as_mut().unwrap().step = 3;
        proven.fail_twin = Some(TwinRunSummary {
            run_id: orig_rec.run_id.clone(),
            event_hash: orig_rec.event_hash.clone(),
            status: RunStatus::Fail,
            steps: 4,
            failure: orig_rec.failure.clone(),
        });
        proven.pass_twin = Some(TwinRunSummary {
            run_id: pass_rec.run_id.clone(),
            event_hash: pass_rec.event_hash.clone(),
            status: RunStatus::Pass,
            steps: 4,
            failure: None,
        });
        proven.replay_config = Some(ProofReplayConfig::from_request_and_policy(
            &tmpl,
            Some(&orig_rec),
            Some(&load_recorded_launch_policy(&orig_rec, Some(&orig_dir))),
        ));
        proven.write_proof_file(&proof_path).unwrap();

        std::fs::write(proj.join("fresh_passes"), "1").unwrap();
        let _ = std::fs::remove_file(&seen_log);

        let verified_path = proj.join("verified_l01.json");
        let verify_args = Wrap::try_parse_from([
            "prove",
            "--verify",
            proof_path.to_str().unwrap(),
            "--store",
            store_dir.to_str().unwrap(),
            "--python",
            mock_py.to_str().unwrap(),
            "--out",
            verified_path.to_str().unwrap(),
        ])
        .unwrap()
        .args;
        let rc = handle_prove(&verify_args).unwrap();
        assert_eq!(rc, 1, "reproduced non-equivalent twin failure must NOT return FIXED (exit 0)");
        let verified = CausalProof::read_proof_file(&verified_path).unwrap();
        assert_ne!(verified.verdict, ProofVerdict::Fixed, "{verified:?}");
        assert!(verified.outcome_breakdown.target_failure >= 1, "{verified:?}");

        let seen_txt = std::fs::read_to_string(&seen_log).unwrap();
        assert!(
            seen_txt.contains("ub=4242") && seen_txt.contains("pi=true") && seen_txt.contains("pstart=26400"),
            "verify must forward restored launch_policy.json settings to worker: {seen_txt}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn s_rust_04_handle_prove_verify_rejects_deterministic_build_proof_with_empty_fail_order() {
        use clap::Parser;
        use rewind_core::prove::{BuildCausalEvidence, PROOF_SCHEMA_VERSION};
        use std::collections::BTreeMap;
        use std::os::unix::fs::PermissionsExt;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: ProveArgs,
        }

        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        let invoked_marker = proj.join("gradlew_invoked.txt");
        let gradlew = proj.join("gradlew");
        std::fs::write(
            &gradlew,
            format!(
                "#!/bin/sh\necho invoked >> \"{}\"\nexit 0\n",
                invoked_marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();

        let proof_path = proj.join("malformed_det_proof.json");
        let out_path = proj.join("verified_out.json");
        let malformed = CausalProof {
            schema_version: PROOF_SCHEMA_VERSION.to_string(),
            verdict: ProofVerdict::Fixed,
            cause_kind: "fixed".to_string(),
            common_prefix_steps: 0,
            minimal_diff_size: 0,
            pivot: None,
            flipped_order: None,
            minimal_events_diff: Vec::new(),
            pass_twin: None,
            fail_twin: None,
            necessity_proven: true,
            sufficiency_proven: true,
            verification: rewind_core::prove::ProofVerification::default(),
            explanation: "forged fixed proof".to_string(),
            original_run_id: None,
            target: Some(":a :b".to_string()),
            seed: None,
            factor: None,
            build_evidence: Some(BuildCausalEvidence {
                project_dir: proj.to_string_lossy().into_owned(),
                tasks: vec![":a".to_string(), ":b".to_string()],
                swapped_pair: (String::new(), String::new()),
                pass_order: Vec::new(),
                fail_order: Vec::new(),
                second_fail_order: Vec::new(),
                pass_output_hashes: BTreeMap::new(),
                fail_output_hashes: BTreeMap::new(),
                divergent_output_paths: Vec::new(),
                kotlin_fix: String::new(),
                groovy_fix: String::new(),
                inputs_fix: String::new(),
                failure_excerpt: Some("Task :a FAILED".to_string()),
                configuration_cache_enabled: None,
                ..Default::default()
            }),
            probes_executed: 1,
            outcome_breakdown: Default::default(),
            snapshot_stats: None,
            replay_target: None,
            replay_config: None,
            signature_matched: None,
        };
        malformed.write_proof_file(&proof_path).unwrap();

        let verify_args = Wrap::try_parse_from([
            "prove",
            "--verify",
            proof_path.to_str().unwrap(),
            "--out",
            out_path.to_str().unwrap(),
        ])
        .unwrap()
        .args;

        let rc = handle_prove(&verify_args).unwrap();
        assert_eq!(rc, 1, "empty failOrder must return inconclusive exit code 1, never 0");
        assert!(!invoked_marker.exists(), "gradlew must not run when failOrder is empty");
        let verified = CausalProof::read_proof_file(&out_path).unwrap();
        assert_eq!(verified.verdict, ProofVerdict::Inconclusive);
        assert_eq!(verified.cause_kind, "inconsistent_build_evidence");
    }
}
