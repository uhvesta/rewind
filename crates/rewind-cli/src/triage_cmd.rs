//! Root-cause triage (`rewind triage`) CLI handler and formatting.

use crate::commands::{infer_check_runtime, RuntimeChoice};
use crate::pointers::{attach_next_json, print_next_pointers};
use anyhow::{bail, Context, Result};
use clap::Args;
use rewind_cli_common::cli::{
    parse_duration_ns, resolve_wall_timeout_ms, CheckArgs, CliGranularity, CliStrategy,
    PerturbationArgs,
};
use rewind_cli_common::commands::{
    flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe, CliBackend,
};
use rewind_core::log_signatures::SignatureCategory;
use rewind_core::runner::{RunMode, RunRequest, WorkerAdapter, WorkerCommand};
use rewind_core::schema::{
    RunRecord, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::{resolve_store_dir, resolve_store_for_run, RunStore};
use rewind_core::triage::{
    classify_triage_observations, run_triage, TriageObservations, TriageReport, TriageRequest,
    DEFAULT_TRIAGE_ORDER_SEEDS,
};
use rewindjvm_cli::{JvmBackend, JvmCliExtra};
use rewindpy_cli::{PythonBackend, PythonCliExtra};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// CLI arguments for `rewind triage`.
#[derive(Clone, Debug, Args)]
pub struct TriageArgs {
    /// Target runtime (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Existing recorded run ID (or unique >=4 char prefix) to classify without re-running.
    #[arg(long, value_name = "RUN_ID")]
    pub run_id: Option<String>,

    /// Optional build/test console log file for offline or augmented signature matching.
    #[arg(long, value_name = "PATH")]
    pub log: Option<PathBuf>,

    /// Optional enclosing suite/module target to compare against isolated test execution.
    #[arg(long, value_name = "TARGET")]
    pub suite: Option<String>,

    /// Number of `--test-order-seed` probes for suite/module-level targets.
    #[arg(long, default_value_t = DEFAULT_TRIAGE_ORDER_SEEDS, value_name = "N")]
    pub order_seeds: u64,

    /// Base deterministic scheduler seed for live probes.
    #[arg(long, default_value_t = 0, env = "REWIND_SEED", value_name = "U64")]
    pub seed: u64,

    /// Maximum scheduler steps per live probe execution.
    #[arg(long, default_value_t = 100_000, value_name = "U64")]
    pub max_steps: u64,

    /// Virtual timeout per live probe execution (e.g. `30s`, `500ms`).
    #[arg(long, default_value = "30s", value_name = "DUR")]
    pub timeout_virtual: String,

    /// Wall-clock watchdog timeout per worker run (ms or duration like `10s`, `2m`).
    #[arg(long, env = "REWIND_WALL_TIMEOUT_MS", value_name = "MS_OR_DUR")]
    pub wall_timeout: Option<String>,

    /// Override Rewind run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON (`TriageReport`) including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// JVM runtime options when probing a JVM target.
    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    /// Python runtime options when probing a Python target.
    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,

    /// Test target(s) to probe and classify.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TARGET",
        help_heading = "Arguments"
    )]
    pub target: Vec<String>,
}

struct PassiveTriageAdapter;

impl WorkerAdapter for PassiveTriageAdapter {
    fn build_command(
        &self,
        _req: &RunRequest,
        _config_path: &Path,
        _run_dir: &Path,
    ) -> Result<WorkerCommand> {
        bail!("passive triage adapter cannot launch live worker processes")
    }
}

fn unmanaged_block_ms_from_env() -> u64 {
    std::env::var("REWIND_UNMANAGED_BLOCK_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(2000)
}

fn build_request_from_record(
    rec: &RunRecord,
    target_kind: String,
    preempt_on: String,
    args: &TriageArgs,
    wall_timeout_ms: u64,
) -> RunRequest {
    RunRequest {
        runtime: rec.runtime,
        target: rec.target.clone(),
        mode: RunMode::Check,
        strategy: rec.strategy,
        seed: rec.seed,
        depth: rec.depth,
        max_steps: rec.max_steps.max(1),
        timeout_virtual_ns: rec.timeout_virtual_ns,
        debug: false,
        inputs_hash: rec.inputs_hash.clone(),
        runtime_version: rec.runtime_version.clone(),
        unmanaged_block_ms: unmanaged_block_ms_from_env(),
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
        perturbations: rec.perturbations.clone(),
        pct_horizon: None,
        conflict_sites: Vec::new(),
        first_concurrent_step: None,
        last_concurrent_step: None,
        pass_fast: false,
        no_cache: true,
        wall_timeout_ms,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: false,
        port_range_base: None,
        port_range_size: None,
        netns: false,
        snapshot: rewind_core::snapshot::SnapshotRunConfig::default(),
        no_warm_pool: false,
    }
    .with_seed(args.seed)
}

trait RunRequestExt {
    fn with_seed(self, seed: u64) -> Self;
}

impl RunRequestExt for RunRequest {
    fn with_seed(mut self, seed: u64) -> Self {
        if seed != 0 {
            self.seed = seed;
        }
        self
    }
}

fn resolve_adapter_for_existing(
    choice: RuntimeChoice,
    rec: &RunRecord,
    jvm: &JvmCliExtra,
    python: &PythonCliExtra,
) -> (Box<dyn WorkerAdapter>, String, String) {
    let runtime = match choice {
        RuntimeChoice::Auto => rec.runtime,
        RuntimeChoice::Jvm => RuntimeKind::Jvm,
        RuntimeChoice::Python => RuntimeKind::Python,
    };
    let resolved = match runtime {
        RuntimeKind::Jvm => JvmBackend { extra: jvm.clone() }.resolve_for_existing(rec),
        RuntimeKind::Python => PythonBackend {
            extra: python.clone(),
        }
        .resolve_for_existing(rec),
    };
    match resolved {
        Ok(tuple) => tuple,
        Err(_) => (
            Box::new(PassiveTriageAdapter),
            "unknown".to_string(),
            "line".to_string(),
        ),
    }
}

/// Format a [`TriageReport`] for human-readable terminal output (excluding trailing `next:` pointers).
pub fn render_triage_human(report: &TriageReport) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "triage: category={} target={} runs_executed={}",
        report.category, report.target, report.runs_executed
    ));
    lines.push(format!("summary: {}", report.summary));

    if !report.diagnostics.is_empty() {
        lines.push(format!("diagnostics ({}):", report.diagnostics.len()));
        for diag in &report.diagnostics {
            lines.push(format!("  - {diag}"));
        }
    }

    if !report.signatures.is_empty() {
        lines.push(format!("signatures ({}):", report.signatures.len()));
        for sig in &report.signatures {
            let cat = match sig.category {
                SignatureCategory::Infra => "infra",
                SignatureCategory::Code => "code",
            };
            lines.push(format!(
                "  - [{cat}] {} ({}): {}",
                sig.label, sig.id, sig.matched_text
            ));
        }
    }

    if report.recommended_verify_seeds > 0 {
        lines.push(format!(
            "recommendedVerifySeeds: {}",
            report.recommended_verify_seeds
        ));
    }

    lines.join("\n")
}

fn emit_triage_output(
    report: &TriageReport,
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let val = attach_next_json(
            serde_json::to_value(report)?,
            report.next_commands.clone(),
        );
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    let rendered = render_triage_human(report);
    for line in rendered.lines() {
        if !write_line_ignoring_broken_pipe(out, format_args!("{line}"))? {
            return flush_ignoring_broken_pipe(out);
        }
    }
    print_next_pointers(out, &report.next_commands)?;
    flush_ignoring_broken_pipe(out)
}

fn extract_positional_suite_tests(tokens: &[String]) -> Vec<String> {
    const TWO_TOKEN_FLAGS: &[&str] = &[
        "-k",
        "-m",
        "-c",
        "-o",
        "-W",
        "-p",
        "-n",
        "-t",
        "--rootdir",
        "--confcutdir",
        "--maxfail",
        "--tb",
        "--junitxml",
        "--junit-xml",
        "--capture",
        "--durations",
        "--basetemp",
        "--ignore",
        "--ignore-glob",
        "--deselect",
        "--pattern",
        "--start-directory",
        "--top-level-directory",
    ];
    let mut out = Vec::new();
    let mut skip_next = false;
    let mut after_double_dash = false;
    for tok in tokens {
        let trimmed = tok.trim();
        if trimmed.is_empty() {
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if !after_double_dash && trimmed == "--" {
            after_double_dash = true;
            continue;
        }
        if !after_double_dash && trimmed.starts_with('-') {
            if !trimmed.contains('=') && TWO_TOKEN_FLAGS.contains(&trimmed) {
                skip_next = true;
            }
            continue;
        }
        out.push(trimmed.to_string());
    }
    out
}

pub(crate) fn build_triage_request(
    base_req: RunRequest,
    args: &TriageArgs,
    existing_run_id: Option<String>,
    project_dir: PathBuf,
) -> TriageRequest {
    let suite_tests = if existing_run_id.is_none() && args.suite.is_none() {
        let positional = extract_positional_suite_tests(&args.target);
        if positional.len() > 1 {
            positional
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    TriageRequest {
        base_req,
        suite_target: args.suite.clone(),
        suite_tests,
        order_seeds: args.order_seeds,
        extra_log_path: args.log.clone(),
        existing_run_id,
        project_dir,
    }
}

/// Execute `rewind triage` against an existing run ID, offline log file, or live target.
pub fn handle_triage(args: &TriageArgs) -> Result<i32> {
    if args.run_id.is_none() && args.log.is_none() && args.target.is_empty() {
        bail!("triage requires at least one of --run-id, --log, or <TARGET>");
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    let report = if let Some(rid) = args.run_id.as_deref().filter(|_| args.target.is_empty()) {
        let (store, rec, _, _) = resolve_store_for_run(rid, args.store.as_deref(), None)?;
        let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;
        let (adapter, target_kind, preempt_on) =
            resolve_adapter_for_existing(args.runtime, &rec, &args.jvm, &args.python);
        let base_req =
            build_request_from_record(&rec, target_kind, preempt_on, args, wall_timeout_ms);
        let req = build_triage_request(base_req, args, Some(rec.run_id), cwd);
        run_triage(&store, adapter.as_ref(), &req)?
    } else if let Some(log_path) = args
        .log
        .as_deref()
        .filter(|_| args.target.is_empty() && args.run_id.is_none())
    {
        let content = fs::read_to_string(log_path)
            .with_context(|| format!("failed to read triage log {}", log_path.display()))?;
        let target = args
            .suite
            .clone()
            .unwrap_or_else(|| log_path.display().to_string());
        let obs = TriageObservations {
            target,
            suite_target: args.suite.clone(),
            suite_tests: Vec::new(),
            project_dir: cwd,
            runs_executed: 0,
            isolated_run: None,
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: Some((log_path.display().to_string(), content)),
            prior_runs: Vec::new(),
        };
        classify_triage_observations(&obs)
    } else {
        let timeout_virtual_ns = parse_duration_ns(&args.timeout_virtual)?;
        let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;
        let runtime = infer_check_runtime(
            args.runtime,
            &args.target,
            &args.jvm,
            &args.python,
            &cwd,
        );
        let check_args = CheckArgs {
            seeds: 1,
            seed: args.seed,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_preemptions: 2,
            max_steps: args.max_steps,
            timeout_virtual: args.timeout_virtual.clone(),
            wall_timeout: args.wall_timeout.clone(),
            granularity: CliGranularity::Full,
            keep_passing: 1,
            jobs: Some(1),
            debug: false,
            store: args.store.clone(),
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
            target: args.target.clone(),
        };
        let ctx = match runtime {
            RuntimeKind::Jvm => JvmBackend {
                extra: args.jvm.clone(),
            }
            .resolve_for_check(&check_args, timeout_virtual_ns)?,
            RuntimeKind::Python => PythonBackend {
                extra: args.python.clone(),
            }
            .resolve_for_check(&check_args, timeout_virtual_ns)?,
        };
        let base_req = RunRequest {
            runtime: ctx.runtime,
            target: ctx.target,
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: args.seed,
            depth: 3,
            max_steps: args.max_steps,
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
            granularity: "full".to_string(),
            virtual_cpus: if ctx.virtual_cpus == 0 {
                DEFAULT_VIRTUAL_CPUS
            } else {
                ctx.virtual_cpus
            },
            timezone: if ctx.timezone.is_empty() {
                DEFAULT_TIMEZONE.to_string()
            } else {
                ctx.timezone
            },
            locale: if ctx.locale.is_empty() {
                DEFAULT_LOCALE.to_string()
            } else {
                ctx.locale
            },
            perturbations: ctx.perturbations,
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms,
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
        let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
        let req = build_triage_request(base_req, args, None, cwd);
        run_triage(&store, ctx.adapter.as_ref(), &req)?
    };

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    emit_triage_output(&report, args.json, &mut out)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_core::log_signatures::LogSignatureMatch;
    use rewind_core::schema::RunStatus;
    use rewind_core::triage::TriageCategory;
    use serde_json::Value;
    use tempfile::tempdir;

    fn sample_report() -> TriageReport {
        TriageReport {
            category: TriageCategory::ConcurrencyOrTiming,
            target: "tests/test_race.py::test_buggy".to_string(),
            summary: "Failure exhibits concurrency sensitivity.".to_string(),
            runs_executed: 1,
            order_dependent: false,
            zero_steps: false,
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            isolated_status: Some(RunStatus::Fail),
            isolated_run_id: Some("fail0001".to_string()),
            failing_run_id: Some("fail0001".to_string()),
            signatures: vec![LogSignatureMatch {
                id: "sig_race".to_string(),
                category: SignatureCategory::Code,
                label: "Race signature".to_string(),
                matched_text: "AssertionError: race".to_string(),
                remediation: "Run rewind check".to_string(),
                next_commands: vec!["rewind inspect where fail0001".to_string()],
                source: "fail0001:stderr.log".to_string(),
            }],
            recommended_verify_seeds: 299,
            diagnostics: vec!["concurrent overlap starting at step 3".to_string()],
            next_commands: vec![
                "rewind inspect where fail0001".to_string(),
                "rewind check --all-deterministic --seeds 50 -- tests/test_race.py::test_buggy"
                    .to_string(),
            ],
        }
    }

    #[test]
    fn render_triage_human_formats_all_sections() {
        let report = sample_report();
        let text = render_triage_human(&report);
        for expected in [
            "triage: category=concurrency_or_timing target=tests/test_race.py::test_buggy runs_executed=1",
            "summary: Failure exhibits concurrency sensitivity.",
            "diagnostics (1):",
            "concurrent overlap starting at step 3",
            "signatures (1):",
            "[code] Race signature (sig_race): AssertionError: race",
            "recommendedVerifySeeds: 299",
        ] {
            assert!(text.contains(expected), "missing `{expected}` in:\n{text}");
        }
    }

    #[test]
    fn emit_triage_output_serializes_json_with_next_array() {
        let report = sample_report();
        let mut buf = Vec::new();
        emit_triage_output(&report, true, &mut buf).unwrap();
        let val: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(val["category"], "concurrency_or_timing");
        assert_eq!(val["runsExecuted"], 1);
        assert_eq!(val["recommendedVerifySeeds"], 299);
        let next = val["next"].as_array().unwrap();
        assert_eq!(next.len(), 2);
        assert_eq!(next[0], "rewind inspect where fail0001");
    }

    #[test]
    fn offline_log_classification_detects_infra_signature() {
        let dir = tempdir().unwrap();
        let log_path = dir.path().join("build.log");
        fs::write(
            &log_path,
            "FATAL: java.lang.OutOfMemoryError: Java heap space\n",
        )
        .unwrap();

        let content = fs::read_to_string(&log_path).unwrap();
        let obs = TriageObservations {
            target: log_path.display().to_string(),
            suite_target: None,
            suite_tests: Vec::new(),
            project_dir: dir.path().to_path_buf(),
            runs_executed: 0,
            isolated_run: None,
            suite_run: None,
            order_runs: Vec::new(),
            schedule_runs: Vec::new(),
            entropy_runs: Vec::new(),
            extra_log: Some((log_path.display().to_string(), content)),
            prior_runs: Vec::new(),
        };
        let report = classify_triage_observations(&obs);
        assert_eq!(report.category, TriageCategory::Infrastructure);
        assert!(!report.signatures.is_empty());

        let args = TriageArgs {
            runtime: RuntimeChoice::Auto,
            run_id: None,
            log: Some(log_path),
            suite: None,
            order_seeds: DEFAULT_TRIAGE_ORDER_SEEDS,
            seed: 0,
            max_steps: 100_000,
            timeout_virtual: "30s".to_string(),
            wall_timeout: None,
            store: None,
            json: false,
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            target: Vec::new(),
        };
        assert_eq!(handle_triage(&args).unwrap(), 0);
    }

    #[test]
    fn handle_triage_requires_run_id_log_or_target() {
        let args = TriageArgs {
            runtime: RuntimeChoice::Auto,
            run_id: None,
            log: None,
            suite: None,
            order_seeds: DEFAULT_TRIAGE_ORDER_SEEDS,
            seed: 0,
            max_steps: 100_000,
            timeout_virtual: "30s".to_string(),
            wall_timeout: None,
            store: None,
            json: false,
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            target: Vec::new(),
        };
        assert!(handle_triage(&args).is_err());
    }

    #[test]
    fn ab_rust_06_triage_args_order_seeds_propagates_zero_one_and_unbounded_values() {
        let dir = tempdir().unwrap();
        let make_args = |order_seeds: u64| TriageArgs {
            runtime: RuntimeChoice::Auto,
            run_id: None,
            log: None,
            suite: None,
            order_seeds,
            seed: 0,
            max_steps: 100_000,
            timeout_virtual: "30s".to_string(),
            wall_timeout: None,
            store: None,
            json: false,
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            target: vec!["tests/test_suite.py".to_string()],
        };
        let base_req = RunRequest {
            runtime: RuntimeKind::Python,
            target: "tests/test_suite.py".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:t".to_string(),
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
            perturbations: rewind_core::schema::PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: 5000,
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
        for expected in [0u64, 1, 5] {
            let args = make_args(expected);
            let req = build_triage_request(base_req.clone(), &args, None, dir.path().to_path_buf());
            assert_eq!(req.order_seeds, expected);
        }
    }

    #[test]
    fn ac_rust_03_build_triage_request_treats_multiple_punctuated_targets_as_suite() {
        let dir = tempdir().unwrap();
        let make_args = |target: Vec<&str>| TriageArgs {
            runtime: RuntimeChoice::Auto,
            run_id: None,
            log: None,
            suite: None,
            order_seeds: DEFAULT_TRIAGE_ORDER_SEEDS,
            seed: 0,
            max_steps: 100_000,
            timeout_virtual: "30s".to_string(),
            wall_timeout: None,
            store: None,
            json: false,
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            target: target.into_iter().map(String::from).collect(),
        };
        let base_req = RunRequest {
            runtime: RuntimeKind::Python,
            target: "tests/test_a.py::test_1 tests/test_a.py::test_2".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:t".to_string(),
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
            perturbations: rewind_core::schema::PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: true,
            wall_timeout_ms: 5000,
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

        // Multiple pytest `::` targets -> suite_tests populated.
        let py_args = make_args(vec!["tests/test_a.py::test_1", "tests/test_a.py::test_2"]);
        let py_req = build_triage_request(base_req.clone(), &py_args, None, dir.path().to_path_buf());
        assert_eq!(
            py_req.suite_tests,
            vec![
                "tests/test_a.py::test_1".to_string(),
                "tests/test_a.py::test_2".to_string(),
            ]
        );

        // Multiple JVM `#` targets -> suite_tests populated.
        let mut jvm_base = base_req.clone();
        jvm_base.runtime = RuntimeKind::Jvm;
        jvm_base.target = "com.example.Suite#a com.example.Suite#b".to_string();
        let jvm_args = make_args(vec!["com.example.Suite#a", "com.example.Suite#b"]);
        let jvm_req = build_triage_request(jvm_base, &jvm_args, None, dir.path().to_path_buf());
        assert_eq!(
            jvm_req.suite_tests,
            vec![
                "com.example.Suite#a".to_string(),
                "com.example.Suite#b".to_string(),
            ]
        );

        // Single target plus CLI flags (`-k expr`, `-q`) -> NOT treated as multi-test suite.
        let flagged_args = make_args(vec!["tests/test_a.py::test_1", "-k", "test_1", "-q"]);
        let flagged_req =
            build_triage_request(base_req, &flagged_args, None, dir.path().to_path_buf());
        assert!(flagged_req.suite_tests.is_empty());
    }
}
