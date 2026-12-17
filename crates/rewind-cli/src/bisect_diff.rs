use crate::commands::{infer_check_runtime, RuntimeChoice};
use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg, store_flag};
use anyhow::{bail, Result};
use clap::Args;
use rewind_cli_common::cli::{
    parse_duration_ns, CheckArgs, CliGranularity, CliStrategy, CommonPerturbationArgs,
};
use rewind_cli_common::commands::{
    flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe, CliBackend,
};
use rewind_core::artifact_diff::{
    diff_artifacts_with_writers, ArtifactDiffKind, ArtifactDiffReport, ArtifactEntryDiff,
    DiffCategory, EntryDiffKind,
};
use rewind_core::bisect::{
    bisect_test_order_with_victim_outcomes, test_id_matches, BisectConfig, BisectOutcome,
    BisectReport, VictimBisectOutcome,
};
use rewind_core::repro::test_id_matches_victim;
use rewind_core::runner::{execute_single_run, RunMode, RunRequest};
use rewind_core::schema::{
    classify_outcome, OutcomeClass, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
    DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::{resolve_store_dir, RunStore};
use rewindjvm_cli::{JvmBackend, JvmCliExtra};
use rewindpy_cli::{PythonBackend, PythonCliExtra};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};

/// CLI arguments for `rewind bisect-order`.
#[derive(Clone, Debug, Args)]
pub struct BisectOrderArgs {
    /// Target runtime (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Optional explicit victim test (skips binary search and minimizes prefix before `<TEST>`).
    #[arg(long, value_name = "TEST")]
    pub victim: Option<String>,

    /// Deterministically shuffle `<TESTS>` with this seed before bisecting.
    #[arg(long, value_name = "U64")]
    pub test_order_seed: Option<u64>,

    /// Maximum number of uncached test executions permitted during bisection.
    #[arg(long, default_value_t = 100, value_name = "N")]
    pub max_runs: usize,

    /// Deterministic scheduler seed for each candidate execution.
    #[arg(long, default_value_t = 0, env = "REWIND_SEED", value_name = "U64")]
    pub seed: u64,

    /// Concurrency scheduling strategy (`pct` or `random`).
    #[arg(long, value_enum, default_value_t = CliStrategy::Pct, env = "REWIND_STRATEGY")]
    pub strategy: CliStrategy,

    /// PCT preemption depth budget.
    #[arg(long, default_value_t = 3, env = "REWIND_DEPTH", value_name = "U32")]
    pub depth: u32,

    /// Maximum scheduler steps per candidate execution.
    #[arg(long, default_value_t = 100_000, value_name = "U64")]
    pub max_steps: u64,

    /// Virtual timeout per candidate execution (e.g. `30s`, `500ms`).
    #[arg(long, default_value = "30s", value_name = "DUR")]
    pub timeout_virtual: String,

    /// Scheduling preemption granularity (`full` or `sync`).
    #[arg(long, value_enum, default_value_t = CliGranularity::Full, env = "REWIND_GRANULARITY")]
    pub granularity: CliGranularity,

    /// Enable verbose worker debug logging.
    #[arg(long)]
    pub debug: bool,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Record external I/O events without failing.
    #[arg(long)]
    pub detect_external_io: bool,

    /// Fail runs on unmanaged external I/O.
    #[arg(long)]
    pub fail_on_external_io: bool,

    /// Comma-separated fault injection modes.
    #[arg(long, value_delimiter = ',', value_name = "MODES")]
    pub fault_inject: Vec<String>,

    #[command(flatten, next_help_heading = "Perturbations & Detectors")]
    pub perturbations: CommonPerturbationArgs,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,

    /// Ordered list of tests to delta-debug (at least 1 test).
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TESTS",
        help_heading = "Arguments"
    )]
    pub tests: Vec<String>,
}

/// CLI arguments for `rewind diff-artifacts`.
#[derive(Clone, Debug, Args)]
pub struct DiffArtifactsArgs {
    /// First artifact path (ZIP/JAR/WHL archive, regular file, or directory).
    #[arg(value_name = "PATH_A")]
    pub path_a: PathBuf,

    /// Second artifact path (ZIP/JAR/WHL archive, regular file, or directory).
    #[arg(value_name = "PATH_B")]
    pub path_b: PathBuf,

    /// Maximum number of entry diffs to include in the report.
    #[arg(long, default_value_t = 50, value_name = "N")]
    pub max_entries: usize,

    /// Optional Gradle/build manifest (`artifactWriters`, `task-io-manifest.json`, or `hermeticity-report.json`) for task attribution.
    #[arg(long, value_name = "PATH")]
    pub writers: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// List every differing archive/directory entry individually instead of summarizing repetitive categories.
    #[arg(long)]
    pub per_entry: bool,
}

fn unmanaged_block_ms_from_env() -> u64 {
    std::env::var("REWIND_UNMANAGED_BLOCK_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(2000)
}

/// Result of executing `rewind bisect-order` against a backend.
#[derive(Clone, Debug)]
pub struct BisectOrderExecution {
    pub report: BisectReport,
    pub store_dir: PathBuf,
}

fn run_passed_in_store(store: &RunStore, run_id: &str) -> bool {
    if let Ok((rec, _)) = store.read_run_record(run_id) {
        return classify_outcome(&rec) == OutcomeClass::TargetPass;
    }
    let wr_path = store.root().join(run_id).join(".worker_result.json");
    if let Ok(text) = std::fs::read_to_string(&wr_path) {
        if let Ok(wr) = serde_json::from_str::<rewind_core::schema::WorkerResult>(&text) {
            return wr.status == rewind_core::schema::RunStatus::Pass && wr.exit_code == 0;
        }
    }
    false
}

fn extract_victim_attribution_from_store_with_outcome(
    store: &RunStore,
    run_id: &str,
    explicit_victim: Option<&str>,
    aggregate_passed: Option<bool>,
) -> (Option<bool>, Vec<String>, Vec<String>) {
    let run_dir = store.root().join(run_id);
    let Ok((events, _)) = store.read_run_events(&run_dir) else {
        return (None, Vec::new(), Vec::new());
    };
    let mut passed_tests: Vec<String> = Vec::new();
    let mut failed_tests: Vec<String> = Vec::new();
    for ev in events {
        let res = ev.res.trim();
        if ev.op == "ASSERTION_ENTRY" && !res.is_empty() {
            if ev.detail.trim().is_empty() {
                if !failed_tests.iter().any(|f| f == res)
                    && !passed_tests.iter().any(|p| p == res)
                {
                    passed_tests.push(res.to_string());
                }
            } else {
                passed_tests.retain(|p| p != res);
                if !failed_tests.iter().any(|f| f == res) {
                    failed_tests.push(res.to_string());
                }
            }
        }
    }
    let agg_pass = aggregate_passed.unwrap_or_else(|| run_passed_in_store(store, run_id));
    let victim_failed = explicit_victim.and_then(|victim| {
        if failed_tests
            .iter()
            .any(|t| test_id_matches(t, victim) || test_id_matches_victim(t, victim))
        {
            Some(true)
        } else if passed_tests.iter().any(|t| test_id_matches(t, victim)) {
            Some(false)
        } else if agg_pass
            && passed_tests
                .iter()
                .any(|t| test_id_matches_victim(t, victim))
        {
            Some(false)
        } else {
            None
        }
    });
    (victim_failed, passed_tests, failed_tests)
}

fn extract_victim_attribution_from_store(
    store: &RunStore,
    run_id: &str,
    explicit_victim: Option<&str>,
) -> (Option<bool>, Vec<String>, Vec<String>) {
    extract_victim_attribution_from_store_with_outcome(store, run_id, explicit_victim, None)
}

/// Execute test-order bisection using `backend` and `RunStore`, retaining only
/// `minimal_failing_run_id` and cleaning up ephemeral intermediate/passing runs.
pub fn execute_bisect_order_with_backend(
    args: &BisectOrderArgs,
    backend: &dyn CliBackend,
) -> Result<BisectOrderExecution> {
    rewind_cli_common::cli::validate_cli_strategy(
        args.strategy,
        args.perturbations.target_bci_set.as_deref(),
    )?;
    if args.tests.is_empty() {
        bail!("bisect-order requires at least one test in <TESTS>");
    }
    if args.max_runs == 0 {
        bail!("bisect-order requires --max-runs >= 1");
    }

    let timeout_virtual_ns = parse_duration_ns(&args.timeout_virtual)?;
    let store_dir = resolve_store_dir(args.store.as_deref());
    let store = RunStore::new(store_dir.clone());
    let fault_inject: Vec<String> = args
        .fault_inject
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let bisect_cfg = BisectConfig {
        victim: args.victim.clone(),
        test_order_seed: args.test_order_seed,
        max_runs: args.max_runs,
    };

    let mut created_run_ids: Vec<String> = Vec::new();
    let report = bisect_test_order_with_victim_outcomes(&args.tests, &bisect_cfg, |seq| {
        let check_args = CheckArgs {
            seeds: 1,
            seed: args.seed,
            strategy: args.strategy,
            depth: args.depth,
            max_preemptions: 2,
            max_steps: args.max_steps,
            timeout_virtual: args.timeout_virtual.clone(),
            wall_timeout: None,
            granularity: args.granularity,
            keep_passing: 0,
            jobs: Some(1),
            debug: args.debug,
            store: Some(store_dir.clone()),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: false,
            replay_failures_first: Some(false),
            detect_external_io: args.detect_external_io,
            fail_on_external_io: args.fail_on_external_io,
            fault_inject: fault_inject.clone(),
            all_deterministic: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            no_warm_pool: false,
            // Keep test_order_seed=None for candidate runs so workers execute `seq` verbatim.
            perturbations: args.perturbations.to_perturbation_args(None),
            target: seq.to_vec(),
        };

        let ctx = backend.resolve_for_check(&check_args, timeout_virtual_ns)?;
        let req = RunRequest {
            runtime: ctx.runtime,
            target: ctx.target,
            mode: RunMode::Check,
            strategy: args.strategy.into(),
            seed: args.seed,
            depth: args.depth,
            max_steps: args.max_steps,
            timeout_virtual_ns,
            debug: args.debug,
            inputs_hash: ctx.inputs_hash,
            runtime_version: ctx.runtime_version,
            unmanaged_block_ms: unmanaged_block_ms_from_env(),
            target_kind: ctx.target_kind,
            preempt_on: ctx.preempt_on,
            detect_external_io: args.detect_external_io,
            fail_on_external_io: args.fail_on_external_io,
            fault_inject: fault_inject.clone(),
            granularity: args.granularity.as_str().to_string(),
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
            no_cache: false,
            wall_timeout_ms: rewind_cli_common::cli::resolve_wall_timeout_ms(None)?,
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

        let rec = execute_single_run(&store, ctx.adapter.as_ref(), &req)?;
        created_run_ids.push(rec.run_id.clone());

        let outcome_class = classify_outcome(&rec);
        let (victim_failed, passed_tests, failed_tests) =
            extract_victim_attribution_from_store_with_outcome(
                &store,
                &rec.run_id,
                args.victim.as_deref(),
                Some(outcome_class == OutcomeClass::TargetPass),
            );
        Ok(VictimBisectOutcome {
            outcome: BisectOutcome {
                passed: outcome_class == OutcomeClass::TargetPass,
                outcome_class: Some(outcome_class),
                run_id: Some(rec.run_id),
                failure_message: rec.failure.map(|f| f.message),
            },
            victim_failed,
            passed_tests,
            failed_tests,
        })
    })?;

    for run_id in &created_run_ids {
        let retain = report.minimal_failing_run_id.as_deref() == Some(run_id.as_str())
            || report.invalid_run_id.as_deref() == Some(run_id.as_str());
        if !retain {
            let _ = store.delete_run(run_id);
        }
    }

    Ok(BisectOrderExecution { report, store_dir })
}

fn build_bisect_next_pointers(
    report: &BisectReport,
    runtime: RuntimeKind,
    junit_mode: bool,
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    if let Some(ref run_id) = report.minimal_failing_run_id {
        let mut next = vec![
            format!("rewind inspect where {run_id}{sflag}"),
            format!("rewind replay {run_id}{sflag}"),
        ];
        if !report.minimal_order.is_empty() && report.status != "all_passed" {
            let junit_flag = if runtime == RuntimeKind::Jvm && junit_mode {
                " --junit"
            } else {
                ""
            };
            let quoted: Vec<String> = report
                .minimal_order
                .iter()
                .map(|t| shell_quote_arg(t))
                .collect();
            next.push(format!(
                "rewind check --runtime {runtime}{junit_flag}{sflag} -- {}",
                quoted.join(" ")
            ));
        }
        next
    } else if let Some(ref run_id) = report.invalid_run_id {
        vec![
            format!("rewind inspect where {run_id}{sflag}"),
            format!("rewind inspect ls{sflag}"),
        ]
    } else {
        vec![format!("rewind inspect ls{sflag}")]
    }
}

fn write_bisect_output(
    exec: &BisectOrderExecution,
    runtime: RuntimeKind,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    let r = &exec.report;
    if json_mode {
        let mut val = serde_json::to_value(r)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("runtime".to_string(), Value::String(runtime.to_string()));
            obj.insert(
                "storeDir".to_string(),
                Value::String(exec.store_dir.to_string_lossy().into_owned()),
            );
        }
        let val = attach_next_json(val, next.to_vec());
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        let mut keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "bisect-order ({runtime}): status={} (runs={}, cache_hits={}, truncated={})",
                r.status, r.runs_executed, r.cache_hits, r.truncated_by_budget
            ),
        )?;
        if keep {
            if let Some(ref v) = r.victim {
                keep = write_line_ignoring_broken_pipe(out, format_args!("victim: {v}"))?;
            }
        }
        if keep {
            if let Some(ref p) = r.polluter {
                keep = write_line_ignoring_broken_pipe(out, format_args!("polluter: {p}"))?;
            } else if !r.polluters.is_empty() {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("polluters: {}", r.polluters.join(" ")),
                )?;
            }
        }
        if keep && !r.minimal_order.is_empty() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("minimal order: {}", r.minimal_order.join(" ")),
            )?;
        }
        if keep {
            if let Some(ref run_id) = r.minimal_failing_run_id {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("minimal failing run: {run_id}"),
                )?;
            }
        }
        if keep && (r.invalid_outcome_class.is_some() || r.invalid_run_id.is_some()) {
            let outcome = r
                .invalid_outcome_class
                .map(|c| c.as_str())
                .unwrap_or("unknown");
            let run_id = r.invalid_run_id.as_deref().unwrap_or("none");
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("invalid probe: outcome={outcome} run={run_id}"),
            )?;
        }
        if keep {
            if let Some(ref msg) = r.failure_message {
                keep = write_line_ignoring_broken_pipe(out, format_args!("failure: {msg}"))?;
            }
        }
        if keep {
            print_next_pointers(out, next)?;
        }
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind bisect-order`.
pub fn handle_bisect_order(args: &BisectOrderArgs) -> Result<i32> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let runtime = infer_check_runtime(
        args.runtime,
        &args.tests,
        &args.jvm,
        &args.python,
        &cwd,
    );

    let exec = match runtime {
        RuntimeKind::Jvm => {
            let backend = JvmBackend {
                extra: args.jvm.clone(),
            };
            execute_bisect_order_with_backend(args, &backend)?
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: args.python.clone(),
            };
            execute_bisect_order_with_backend(args, &backend)?
        }
    };

    let next = build_bisect_next_pointers(
        &exec.report,
        runtime,
        args.jvm.junit,
        args.store.as_deref(),
    );
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_bisect_output(&exec, runtime, &next, args.json, &mut out)?;

    Ok(if exec.report.status == "all_passed" {
        0
    } else {
        1
    })
}

fn entry_diff_label(kind: EntryDiffKind) -> &'static str {
    match kind {
        EntryDiffKind::OnlyInA => "only_in_a",
        EntryDiffKind::OnlyInB => "only_in_b",
        EntryDiffKind::ContentChanged => "content_changed",
        EntryDiffKind::TimestampChanged => "timestamp_changed",
        EntryDiffKind::OrderChanged => "order_changed",
        EntryDiffKind::MetadataChanged => "metadata_changed",
    }
}

fn diff_category_label(cat: DiffCategory) -> &'static str {
    match cat {
        DiffCategory::EntryOrder => "entry_order",
        DiffCategory::Timestamp => "timestamp",
        DiffCategory::Permissions => "permissions",
        DiffCategory::EmbeddedAbsolutePath => "embedded_absolute_path",
        DiffCategory::EmbeddedHostnameOrUser => "embedded_hostname_or_user",
        DiffCategory::ReorderedLines => "reordered_lines",
        DiffCategory::LambdaNumbering => "lambda_numbering",
        DiffCategory::ContentDiff => "content_diff",
    }
}

fn build_diff_next_pointers(report: &ArtifactDiffReport) -> Vec<String> {
    match report.kind {
        ArtifactDiffKind::Identical => vec!["rewind inspect ls".to_string()],
        ArtifactDiffKind::TimestampOnly
        | ArtifactDiffKind::OrderOnly
        | ArtifactDiffKind::MetadataOnly
        | ArtifactDiffKind::ContentDiff => vec![
            "rewind build diagnose".to_string(),
            "rewind build verify cache".to_string(),
            "rewind build check --seeds 10".to_string(),
        ],
    }
}

fn format_entry_categories(d: &ArtifactEntryDiff) -> String {
    if !d.categories.is_empty() {
        let labels: Vec<&str> = d.categories.iter().map(|c| diff_category_label(*c)).collect();
        format!(" [{}]", labels.join(", "))
    } else if let Some(c) = d.category {
        format!(" [{}]", diff_category_label(c))
    } else {
        String::new()
    }
}

fn write_entry_diff_line(d: &ArtifactEntryDiff, out: &mut impl Write) -> Result<bool> {
    let cat_part = format_entry_categories(d);
    let writer_part = d
        .writer_task
        .as_deref()
        .map(|w| format!(" writer={w}"))
        .unwrap_or_default();
    if !write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "  [{}]{cat_part}{writer_part} {}: {}",
            entry_diff_label(d.kind),
            d.path,
            d.detail
        ),
    )? {
        return Ok(false);
    }
    for td in &d.text_diffs {
        if !write_line_ignoring_broken_pipe(out, format_args!("    diff: {td}"))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn collect_unique_remediations(report: &ArtifactDiffReport) -> Vec<String> {
    let mut remediations = Vec::new();
    for rem in &report.remediations {
        if !remediations.contains(rem) {
            remediations.push(rem.clone());
        }
    }
    if remediations.is_empty() {
        for d in &report.entry_diffs {
            if let Some(ref rem) = d.remediation {
                if !remediations.contains(rem) {
                    remediations.push(rem.clone());
                }
            }
        }
    }
    remediations
}

#[cfg(test)]
fn write_diff_output(
    report: &ArtifactDiffReport,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    write_diff_output_with_options(report, next, json_mode, false, out)
}

fn write_diff_output_with_options(
    report: &ArtifactDiffReport,
    next: &[String],
    json_mode: bool,
    per_entry: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let val = attach_next_json(serde_json::to_value(report)?, next.to_vec());
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        let mut keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "diff-artifacts: kind={} type={} (entries={} vs {}, diffs={})",
                report.kind,
                report.artifact_type,
                report.entries_a,
                report.entries_b,
                report.total_diffs
            ),
        )?;
        if keep && report.kind != ArtifactDiffKind::Identical {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "counts: only_in_a={} only_in_b={} content_changed={} timestamp_changed={} order_changed={} metadata_changed={}",
                    report.only_in_a,
                    report.only_in_b,
                    report.content_changed,
                    report.timestamp_changed,
                    report.order_changed,
                    report.metadata_changed
                ),
            )?;
        }
        if keep && !report.categories.is_empty() {
            let cat_list: Vec<&str> = report
                .categories
                .iter()
                .map(|c| diff_category_label(*c))
                .collect();
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("categories: {}", cat_list.join(", ")),
            )?;
        }
        if keep {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("summary: {}", report.summary),
            )?;
        }
        if keep {
            if per_entry {
                for d in &report.entry_diffs {
                    if !write_entry_diff_line(d, out)? {
                        keep = false;
                        break;
                    }
                }
            } else {
                let mut ts_entries: Vec<&ArtifactEntryDiff> = Vec::new();
                let mut order_entries: Vec<&ArtifactEntryDiff> = Vec::new();
                let mut meta_entries: Vec<&ArtifactEntryDiff> = Vec::new();

                for d in &report.entry_diffs {
                    match d.kind {
                        EntryDiffKind::TimestampChanged => ts_entries.push(d),
                        EntryDiffKind::OrderChanged => order_entries.push(d),
                        EntryDiffKind::MetadataChanged => meta_entries.push(d),
                        EntryDiffKind::ContentChanged
                        | EntryDiffKind::OnlyInA
                        | EntryDiffKind::OnlyInB => {
                            if !write_entry_diff_line(d, out)? {
                                keep = false;
                                break;
                            }
                        }
                    }
                }

                if keep && (!ts_entries.is_empty() || report.timestamp_changed > 0) {
                    let total = report.timestamp_changed.max(ts_entries.len());
                    let examples: Vec<&str> =
                        ts_entries.iter().take(3).map(|d| d.path.as_str()).collect();
                    let extra = total.saturating_sub(examples.len());
                    let more_part = if extra > 0 {
                        format!(" (+{extra} more)")
                    } else {
                        String::new()
                    };
                    let ts_delta = ts_entries
                        .iter()
                        .find_map(|d| match (&d.timestamp_a, &d.timestamp_b) {
                            (Some(a), Some(b)) => Some(format!(" ({a} -> {b})")),
                            _ => None,
                        })
                        .or_else(|| ts_entries.first().map(|d| format!(" ({})", d.detail)))
                        .unwrap_or_default();
                    let list_part = if examples.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", examples.join(", "))
                    };
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!(
                            "  [timestamp_changed] {total} entry(ies){ts_delta}{list_part}{more_part}"
                        ),
                    )?;
                }

                if keep && (!order_entries.is_empty() || report.order_changed > 0) {
                    let total = report.order_changed.max(order_entries.len());
                    let examples: Vec<String> = order_entries
                        .iter()
                        .take(3)
                        .map(|d| match (d.index_a, d.index_b) {
                            (Some(ia), Some(ib)) => format!("{} ({ia} -> {ib})", d.path),
                            _ => d.path.clone(),
                        })
                        .collect();
                    let extra = total.saturating_sub(examples.len());
                    let more_part = if extra > 0 {
                        format!(" (+{extra} more)")
                    } else {
                        String::new()
                    };
                    let list_part = if examples.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", examples.join(", "))
                    };
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!(
                            "  [order_changed] {total} entry(ies){list_part}{more_part}"
                        ),
                    )?;
                }

                if keep && (!meta_entries.is_empty() || report.metadata_changed > 0) {
                    let total = report.metadata_changed.max(meta_entries.len());
                    let examples: Vec<String> = meta_entries
                        .iter()
                        .take(3)
                        .map(|d| format!("{} ({})", d.path, d.detail))
                        .collect();
                    let extra = total.saturating_sub(examples.len());
                    let more_part = if extra > 0 {
                        format!(" (+{extra} more)")
                    } else {
                        String::new()
                    };
                    let list_part = if examples.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", examples.join(", "))
                    };
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!(
                            "  [metadata_changed] {total} entry(ies){list_part}{more_part}"
                        ),
                    )?;
                }
            }
        }
        if keep && report.truncated {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  ... truncated ({} of {} diffs shown)",
                    report.entry_diffs.len(),
                    report.total_diffs
                ),
            )?;
        }
        if keep {
            for rem in collect_unique_remediations(report) {
                if !write_line_ignoring_broken_pipe(out, format_args!("  remediation: {rem}"))? {
                    keep = false;
                    break;
                }
            }
        }
        if keep {
            print_next_pointers(out, next)?;
        }
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind diff-artifacts`.
pub fn handle_diff_artifacts(args: &DiffArtifactsArgs) -> Result<i32> {
    let report = diff_artifacts_with_writers(
        &args.path_a,
        &args.path_b,
        args.max_entries,
        args.writers.as_deref(),
    )?;
    let next = build_diff_next_pointers(&report);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_diff_output_with_options(&report, &next, args.json, args.per_entry, &mut out)?;

    let exit_code = if report.kind == ArtifactDiffKind::Identical {
        0
    } else {
        1
    };
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_cli_common::commands::ResolvedRunContext;
    use rewind_core::events::{compute_event_hash, serialize_events};
    use rewind_core::runner::{WorkerAdapter, WorkerCommand};
    use rewind_core::schema::{
        CanonicalEvent, EventKind, FailureInfo, RunRecord, RunStatus, WorkerResult,
    };
    use std::fs;
    use tempfile::tempdir;

    struct MockOrderPollutionBackend {
        python_script: PathBuf,
    }

    impl WorkerAdapter for MockOrderPollutionBackend {
        fn build_command(
            &self,
            req: &RunRequest,
            run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let tests: Vec<&str> = req.target.split_whitespace().collect();
            let p_idx = tests.iter().position(|&t| t == "test_polluter");
            let v_idx = tests.iter().position(|&t| t == "test_victim");
            let passed = !matches!((p_idx, v_idx), (Some(p), Some(v)) if p < v);

            let events = vec![CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: String::new(),
                res: String::new(),
                detail: req.target.clone(),
            }];
            let events_text = serialize_events(&events)?;
            fs::write(run_dir.join("events.jsonl"), &events_text)?;
            let hash = compute_event_hash(&events_text);
            let result = WorkerResult {
                status: if passed {
                    RunStatus::Pass
                } else {
                    RunStatus::Fail
                },
                exit_code: if passed { 0 } else { 1 },
                steps: 1,
                virtual_time_ns: 0,
                event_count: Some(1),
                event_hash: Some(hash),
                failure: (!passed).then(|| FailureInfo {
                    kind: "assertion_error".to_string(),
                    message: "polluted state detected in test_victim".to_string(),
                    step: Some(0),
                    thread: Some("T0".to_string()),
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
            };
            fs::write(
                run_dir.join(".worker_result.json"),
                serde_json::to_string(&result)?,
            )?;

            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "exit 0".to_string()],
                env: Vec::new(),
                cwd: Some(self.python_script.clone()),
            })
        }
    }

    impl CliBackend for MockOrderPollutionBackend {
        fn tool_name(&self) -> &'static str {
            "mock"
        }

        fn resolve_for_check(
            &self,
            args: &CheckArgs,
            _timeout_virtual_ns: u64,
        ) -> Result<ResolvedRunContext> {
            let target = args.target.join(" ");
            let mut perturbations = args.perturbations.to_config();
            // Ensure candidate execution never re-shuffles the explicit candidate order.
            assert_eq!(perturbations.test_order_seed, None);
            perturbations.test_order_seed = None;
            Ok(ResolvedRunContext {
                runtime: RuntimeKind::Python,
                runtime_version: "3.12.0".to_string(),
                target: target.clone(),
                target_kind: "pytest".to_string(),
                preempt_on: "line".to_string(),
                inputs_hash: format!("sha256:{}", target.len()),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations,
                adapter: Box::new(MockOrderPollutionBackend {
                    python_script: self.python_script.clone(),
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

    #[test]
    fn bisect_order_driver_finds_pair_and_cleans_up_ephemeral_runs() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("runs");
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();

        let args = BisectOrderArgs {
            runtime: RuntimeChoice::Python,
            victim: None,
            test_order_seed: None,
            max_runs: 50,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_steps: 1000,
            timeout_virtual: "30s".to_string(),
            granularity: CliGranularity::Full,
            debug: false,
            store: Some(store_path.clone()),
            json: false,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            perturbations: CommonPerturbationArgs::default(),
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            tests: vec![
                "test_a".to_string(),
                "test_polluter".to_string(),
                "test_b".to_string(),
                "test_c".to_string(),
                "test_victim".to_string(),
                "test_d".to_string(),
            ],
        };

        let backend = MockOrderPollutionBackend {
            python_script: work_dir,
        };
        let exec = execute_bisect_order_with_backend(&args, &backend).unwrap();

        assert_eq!(exec.report.status, "found_pair");
        assert_eq!(exec.report.polluter.as_deref(), Some("test_polluter"));
        assert_eq!(exec.report.victim.as_deref(), Some("test_victim"));
        assert_eq!(
            exec.report.minimal_order,
            vec!["test_polluter".to_string(), "test_victim".to_string()]
        );
        let retained_id = exec.report.minimal_failing_run_id.clone().unwrap();

        let store = RunStore::new(store_path);
        let stored_runs = store.list_runs(None, None, 50).unwrap();
        assert_eq!(stored_runs.len(), 1);
        assert_eq!(stored_runs[0].run_id, retained_id);
        assert_eq!(stored_runs[0].target, "test_polluter test_victim");
    }

    #[test]
    fn bisect_order_inconclusive_output_and_next_pointers_surface_invalid_probe() {
        let report = BisectReport {
            status: "inconclusive".to_string(),
            initial_order: vec!["t0".to_string(), "t1".to_string()],
            minimal_order: Vec::new(),
            dependency_kind: None,
            state_setters: Vec::new(),
            polluter: None,
            polluters: Vec::new(),
            victim: None,
            runs_executed: 2,
            cache_hits: 0,
            truncated_by_budget: false,
            minimal_failing_run_id: None,
            invalid_outcome_class: Some(OutcomeClass::HarnessError),
            invalid_run_id: Some("run_invalid_99".to_string()),
            failure_message: Some(
                "inconclusive: probe returned invalid outcome 'harness_error' (run_id=run_invalid_99)"
                    .to_string(),
            ),
            history: Vec::new(),
        };
        let next = build_bisect_next_pointers(&report, RuntimeKind::Python, false, None);
        assert_eq!(
            next,
            vec![
                "rewind inspect where run_invalid_99".to_string(),
                "rewind inspect ls".to_string(),
            ]
        );

        let exec = BisectOrderExecution {
            report,
            store_dir: PathBuf::from(".rewind-rt/runs"),
        };
        let mut buf = Vec::new();
        write_bisect_output(&exec, RuntimeKind::Python, &next, false, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("status=inconclusive"));
        assert!(text.contains("invalid probe: outcome=harness_error run=run_invalid_99"));
        assert!(text.contains("next: rewind inspect where run_invalid_99"));
    }

    fn build_test_stored_zip(entries: &[(&str, &[u8], u16, u16)]) -> Vec<u8> {
        use rewind_core::artifact_diff::crc32_ieee;

        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data, dos_time, dos_date) in entries {
            let local_offset = out.len() as u32;
            let crc = crc32_ieee(data);
            let name_bytes = name.as_bytes();
            let size = data.len() as u32;

            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&dos_time.to_le_bytes());
            out.extend_from_slice(&dos_date.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&dos_time.to_le_bytes());
            cd.extend_from_slice(&dos_date.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn diff_artifacts_writers_manifest_attribution_and_categories() {
        let dir = tempdir().unwrap();
        let jar_a = dir.path().join("a.jar");
        let jar_b = dir.path().join("b.jar");
        let manifest = dir.path().join("writers.json");

        fs::write(
            &jar_a,
            build_test_stored_zip(&[(
                "META-INF/build.properties",
                b"build.dir=/Users/alice/workspace/a\n",
                0x0800,
                0x5821,
            )]),
        )
        .unwrap();
        fs::write(
            &jar_b,
            build_test_stored_zip(&[(
                "META-INF/build.properties",
                b"build.dir=/home/bob/ci/b\n",
                0x0800,
                0x5821,
            )]),
        )
        .unwrap();
        fs::write(
            &manifest,
            r#"{"artifactWriters": {"build/resources/main/META-INF/build.properties": ":processResources"}}"#,
        )
        .unwrap();

        let args = DiffArtifactsArgs {
            path_a: jar_a.clone(),
            path_b: jar_b.clone(),
            max_entries: 50,
            writers: Some(manifest.clone()),
            json: false,
            per_entry: false,
        };
        let exit_code = handle_diff_artifacts(&args).unwrap();
        assert_eq!(exit_code, 1);

        let report =
            diff_artifacts_with_writers(&jar_a, &jar_b, 50, Some(&manifest)).unwrap();
        assert_eq!(report.categories, vec![DiffCategory::EmbeddedAbsolutePath]);
        assert_eq!(
            report.entry_diffs[0].writer_task.as_deref(),
            Some(":processResources")
        );

        let next = build_diff_next_pointers(&report);
        let mut text_buf = Vec::new();
        write_diff_output(&report, &next, false, &mut text_buf).unwrap();
        let text_out = String::from_utf8(text_buf).unwrap();
        assert!(text_out.contains("categories: embedded_absolute_path"));
        assert!(text_out.contains("[embedded_absolute_path]"));
        assert!(text_out.contains("writer=:processResources"));
        assert!(text_out.contains("remediation:"));
        assert!(text_out.contains("next: rewind build diagnose"));
        assert!(text_out.contains("next: rewind build verify cache"));
        assert!(text_out.contains("next: rewind build check --seeds 10"));

        let mut json_buf = Vec::new();
        write_diff_output(&report, &next, true, &mut json_buf).unwrap();
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed["categories"][0], "embedded_absolute_path");
        assert_eq!(
            parsed["writerAttribution"]["META-INF/build.properties"],
            ":processResources"
        );
        assert!(parsed["next"].as_array().unwrap().len() >= 3);
    }

    #[test]
    fn diff_artifacts_concise_human_output_groups_timestamps_and_shows_manifest_text_diffs() {
        let dir = tempdir().unwrap();
        let jar_a = dir.path().join("a.jar");
        let jar_b = dir.path().join("b.jar");

        let names: Vec<String> = (0..10).map(|i| format!("pkg/entry_{i:02}.txt")).collect();
        let mut entries_a: Vec<(&str, &[u8], u16, u16)> = names
            .iter()
            .map(|n| (n.as_str(), b"ok".as_slice(), 0x0800u16, 0x5821u16))
            .collect();
        let mut entries_b: Vec<(&str, &[u8], u16, u16)> = names
            .iter()
            .map(|n| (n.as_str(), b"ok".as_slice(), 0x1000u16, 0x5821u16))
            .collect();

        let man_a = b"Manifest-Version: 1.0\r\nBnd-LastModified: 1700000000001\r\nBuild-Time: 2026-12-13T01:00:00Z\r\n";
        let man_b = b"Manifest-Version: 1.0\r\nBnd-LastModified: 1700000000002\r\nBuild-Time: 2026-12-13T02:00:00Z\r\n";
        entries_a.push(("META-INF/MANIFEST.MF", man_a, 0x0800, 0x5821));
        entries_b.push(("META-INF/MANIFEST.MF", man_b, 0x0800, 0x5821));

        fs::write(&jar_a, build_test_stored_zip(&entries_a)).unwrap();
        fs::write(&jar_b, build_test_stored_zip(&entries_b)).unwrap();

        let report = diff_artifacts_with_writers(&jar_a, &jar_b, 50, None).unwrap();
        let next = build_diff_next_pointers(&report);

        let mut concise_buf = Vec::new();
        write_diff_output_with_options(&report, &next, false, false, &mut concise_buf).unwrap();
        let concise = String::from_utf8(concise_buf).unwrap();

        assert_eq!(concise.matches("[timestamp_changed]").count(), 1, "{concise}");
        assert!(concise.contains("10"), "{concise}");
        assert!(concise.contains("(+7 more)"), "{concise}");
        assert!(concise.contains("diff: Bnd-LastModified:"), "{concise}");
        assert!(concise.contains("diff: Build-Time:"), "{concise}");
        assert_eq!(concise.matches("-noextraheaders: true").count(), 1, "{concise}");
        assert!(concise.lines().count() < 30, "line count={}\n{concise}", concise.lines().count());

        let mut verbose_buf = Vec::new();
        write_diff_output_with_options(&report, &next, false, true, &mut verbose_buf).unwrap();
        let verbose = String::from_utf8(verbose_buf).unwrap();

        assert_eq!(verbose.matches("[timestamp_changed]").count(), 10, "{verbose}");
        for name in &names {
            assert!(verbose.contains(name), "missing {name} in:\n{verbose}");
        }
        assert_eq!(verbose.matches("-noextraheaders: true").count(), 1, "{verbose}");
    }

    struct MockBystanderBackend {
        work_dir: PathBuf,
        emit_assertion_entries: bool,
        has_real_polluter: bool,
    }

    impl WorkerAdapter for MockBystanderBackend {
        fn build_command(
            &self,
            req: &RunRequest,
            run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let tests: Vec<&str> = req.target.split_whitespace().collect();
            let brittle_failed = tests.iter().any(|&t| t == "test_brittle");
            let p_idx = tests.iter().position(|&t| t == "test_polluter");
            let v_idx = tests.iter().position(|&t| t == "test_victim");
            let victim_failed =
                self.has_real_polluter && matches!((p_idx, v_idx), (Some(p), Some(v)) if p < v);
            let passed = !brittle_failed && !victim_failed;

            let mut events = vec![CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: String::new(),
                res: String::new(),
                detail: req.target.clone(),
            }];
            if self.emit_assertion_entries {
                for (i, t) in tests.iter().enumerate() {
                    let detail = if (*t == "test_brittle" && brittle_failed)
                        || (*t == "test_victim" && victim_failed)
                    {
                        "AssertionError".to_string()
                    } else {
                        String::new()
                    };
                    events.push(CanonicalEvent {
                        step: (i + 1) as u64,
                        t: ((i + 1) * 10) as u64,
                        tid: "T0".to_string(),
                        kind: EventKind::Step,
                        op: "ASSERTION_ENTRY".to_string(),
                        loc: String::new(),
                        res: (*t).to_string(),
                        detail,
                    });
                }
            }
            let events_text = serialize_events(&events)?;
            fs::write(run_dir.join("events.jsonl"), &events_text)?;
            let hash = compute_event_hash(&events_text);
            let result = WorkerResult {
                status: if passed {
                    RunStatus::Pass
                } else {
                    RunStatus::Fail
                },
                exit_code: if passed { 0 } else { 1 },
                steps: events.len() as u64,
                virtual_time_ns: 10,
                event_count: Some(events.len() as u64),
                event_hash: Some(hash),
                failure: (!passed).then(|| FailureInfo {
                    kind: "assertion_error".to_string(),
                    message: "AssertionError: generic failure".to_string(),
                    step: Some(1),
                    thread: Some("T0".to_string()),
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
            };
            fs::write(
                run_dir.join(".worker_result.json"),
                serde_json::to_string(&result)?,
            )?;
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "exit 0".to_string()],
                env: Vec::new(),
                cwd: Some(self.work_dir.clone()),
            })
        }
    }

    impl CliBackend for MockBystanderBackend {
        fn tool_name(&self) -> &'static str {
            "mock_bystander"
        }

        fn resolve_for_check(
            &self,
            args: &CheckArgs,
            _timeout_virtual_ns: u64,
        ) -> Result<ResolvedRunContext> {
            let target = args.target.join(" ");
            Ok(ResolvedRunContext {
                runtime: RuntimeKind::Python,
                runtime_version: "3.12.0".to_string(),
                target: target.clone(),
                target_kind: "pytest".to_string(),
                preempt_on: "line".to_string(),
                inputs_hash: format!("sha256:{}", target.len()),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: args.perturbations.to_config(),
                adapter: Box::new(MockBystanderBackend {
                    work_dir: self.work_dir.clone(),
                    emit_assertion_entries: self.emit_assertion_entries,
                    has_real_polluter: self.has_real_polluter,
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

    #[test]
    fn ab_rust_05_bisect_order_driver_uses_assertion_entry_attribution_and_prefix_check() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("runs");
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();

        let make_args = |tests: Vec<&str>| BisectOrderArgs {
            runtime: RuntimeChoice::Python,
            victim: Some("test_victim".to_string()),
            test_order_seed: None,
            max_runs: 50,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_steps: 1000,
            timeout_virtual: "30s".to_string(),
            granularity: CliGranularity::Full,
            debug: false,
            store: Some(store_path.clone()),
            json: false,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            perturbations: CommonPerturbationArgs::default(),
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            tests: tests.into_iter().map(String::from).collect(),
        };

        // 1. With ASSERTION_ENTRY per-test attribution, failing bystander yields `all_passed` (no false found_pair).
        let exec_attr_bystander = execute_bisect_order_with_backend(
            &make_args(vec!["test_brittle", "test_victim"]),
            &MockBystanderBackend {
                work_dir: work_dir.clone(),
                emit_assertion_entries: true,
                has_real_polluter: false,
            },
        )
        .unwrap();
        assert_eq!(exec_attr_bystander.report.status, "all_passed");
        assert_eq!(exec_attr_bystander.report.polluter, None);

        // 2. With ASSERTION_ENTRY attribution and real polluter after failing bystander, finds `test_polluter`.
        let exec_attr_real = execute_bisect_order_with_backend(
            &make_args(vec!["test_brittle", "test_polluter", "test_victim"]),
            &MockBystanderBackend {
                work_dir: work_dir.clone(),
                emit_assertion_entries: true,
                has_real_polluter: true,
            },
        )
        .unwrap();
        assert_eq!(exec_attr_real.report.status, "found_pair");
        assert_eq!(
            exec_attr_real.report.polluter.as_deref(),
            Some("test_polluter")
        );

        // 3. Without ASSERTION_ENTRY attribution and generic failure message, failing bystander prefix yields `inconclusive`.
        let exec_unattr = execute_bisect_order_with_backend(
            &make_args(vec!["test_brittle", "test_victim"]),
            &MockBystanderBackend {
                work_dir,
                emit_assertion_entries: false,
                has_real_polluter: false,
            },
        )
        .unwrap();
        assert_eq!(exec_unattr.report.status, "inconclusive");
        assert_eq!(exec_unattr.report.polluter, None);
    }

    struct MockEarlyAbortBrittleBackend {
        work_dir: PathBuf,
        affirmative_victim_pass_with_setter: bool,
    }

    impl WorkerAdapter for MockEarlyAbortBrittleBackend {
        fn build_command(
            &self,
            req: &RunRequest,
            run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let tests: Vec<&str> = req.target.split_whitespace().collect();
            let has_brittle = tests.iter().any(|&t| t == "test_brittle");
            let s_idx = tests.iter().position(|&t| t == "test_setter");
            let v_idx = tests.iter().position(|&t| t == "test_victim");
            let victim_passes = matches!((s_idx, v_idx), (Some(s), Some(v)) if s < v);

            let mut events = vec![CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: String::new(),
                res: String::new(),
                detail: req.target.clone(),
            }];
            let passed;
            if has_brittle {
                // Simulate `-x` early abort: `test_brittle` fails, and `test_victim` only gets
                // an ASSERTION_ENTRY when `affirmative_victim_pass_with_setter` is true and setter ran.
                events.push(CanonicalEvent {
                    step: 1,
                    t: 10,
                    tid: "T0".to_string(),
                    kind: EventKind::Step,
                    op: "ASSERTION_ENTRY".to_string(),
                    loc: String::new(),
                    res: "test_brittle".to_string(),
                    detail: "AssertionError".to_string(),
                });
                if self.affirmative_victim_pass_with_setter && victim_passes {
                    events.push(CanonicalEvent {
                        step: 2,
                        t: 20,
                        tid: "T0".to_string(),
                        kind: EventKind::Step,
                        op: "ASSERTION_ENTRY".to_string(),
                        loc: String::new(),
                        res: "test_victim".to_string(),
                        detail: String::new(),
                    });
                }
                passed = false;
            } else {
                passed = victim_passes;
                if v_idx.is_some() {
                    events.push(CanonicalEvent {
                        step: 1,
                        t: 10,
                        tid: "T0".to_string(),
                        kind: EventKind::Step,
                        op: "ASSERTION_ENTRY".to_string(),
                        loc: String::new(),
                        res: "test_victim".to_string(),
                        detail: if passed {
                            String::new()
                        } else {
                            "AssertionError".to_string()
                        },
                    });
                }
            }

            let events_text = serialize_events(&events)?;
            fs::write(run_dir.join("events.jsonl"), &events_text)?;
            let hash = compute_event_hash(&events_text);
            let result = WorkerResult {
                status: if passed {
                    RunStatus::Pass
                } else {
                    RunStatus::Fail
                },
                exit_code: if passed { 0 } else { 1 },
                steps: events.len() as u64,
                virtual_time_ns: 10,
                event_count: Some(events.len() as u64),
                event_hash: Some(hash),
                failure: (!passed).then(|| FailureInfo {
                    kind: "assertion_error".to_string(),
                    message: "AssertionError: failed".to_string(),
                    step: Some(1),
                    thread: Some("T0".to_string()),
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
            };
            fs::write(
                run_dir.join(".worker_result.json"),
                serde_json::to_string(&result)?,
            )?;
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "exit 0".to_string()],
                env: Vec::new(),
                cwd: Some(self.work_dir.clone()),
            })
        }
    }

    impl CliBackend for MockEarlyAbortBrittleBackend {
        fn tool_name(&self) -> &'static str {
            "mock_early_abort_brittle"
        }

        fn resolve_for_check(
            &self,
            args: &CheckArgs,
            _timeout_virtual_ns: u64,
        ) -> Result<ResolvedRunContext> {
            let target = args.target.join(" ");
            Ok(ResolvedRunContext {
                runtime: RuntimeKind::Python,
                runtime_version: "3.12.0".to_string(),
                target: target.clone(),
                target_kind: "pytest".to_string(),
                preempt_on: "line".to_string(),
                inputs_hash: format!("sha256:{}", target.len()),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: args.perturbations.to_config(),
                adapter: Box::new(MockEarlyAbortBrittleBackend {
                    work_dir: self.work_dir.clone(),
                    affirmative_victim_pass_with_setter: self.affirmative_victim_pass_with_setter,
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

    #[test]
    fn ac_rust_01_driver_preserves_unknown_victim_and_requires_affirmative_pass_for_brittle() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("runs");
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();

        let make_args = |tests: Vec<&str>| BisectOrderArgs {
            runtime: RuntimeChoice::Python,
            victim: Some("test_victim".to_string()),
            test_order_seed: None,
            max_runs: 50,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_steps: 1000,
            timeout_virtual: "30s".to_string(),
            granularity: CliGranularity::Full,
            debug: false,
            store: Some(store_path.clone()),
            json: false,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            perturbations: CommonPerturbationArgs::default(),
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            tests: tests.into_iter().map(String::from).collect(),
        };

        // 1. Brittle victim where `test_brittle` fails and aborts without `test_victim` ASSERTION_ENTRY
        //    must return `inconclusive`, never `found_pair`.
        let exec_abort = execute_bisect_order_with_backend(
            &make_args(vec!["test_brittle", "test_victim"]),
            &MockEarlyAbortBrittleBackend {
                work_dir: work_dir.clone(),
                affirmative_victim_pass_with_setter: false,
            },
        )
        .unwrap();
        assert_eq!(exec_abort.report.status, "inconclusive");
        assert_eq!(exec_abort.report.dependency_kind, None);
        assert!(exec_abort.report.state_setters.is_empty());

        // 2. Direct unit check of `extract_victim_attribution_from_store` returning `None` when
        //    another test failed and victim had no recorded ASSERTION_ENTRY.
        let store = RunStore::new(store_path.clone());
        let (_rid, rdir) = store.allocate_run_dir("attr_unknown_01").unwrap();
        let evs = vec![CanonicalEvent {
            step: 1,
            t: 10,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "ASSERTION_ENTRY".to_string(),
            loc: String::new(),
            res: "test_other".to_string(),
            detail: "AssertionError".to_string(),
        }];
        fs::write(rdir.join("events.jsonl"), serialize_events(&evs).unwrap()).unwrap();
        let (vf, passed, failed) =
            extract_victim_attribution_from_store(&store, "attr_unknown_01", Some("test_victim"));
        assert_eq!(vf, None);
        assert!(passed.is_empty());
        assert_eq!(failed, vec!["test_other".to_string()]);

        // 3. When `test_brittle` fails and aborts before `test_setter` & `test_victim`, ddmin still
        //    recovers `test_setter` via an affirmative passing run `[test_setter, test_victim]`.
        let exec_recovers_setter = execute_bisect_order_with_backend(
            &make_args(vec!["test_brittle", "test_setter", "test_victim"]),
            &MockEarlyAbortBrittleBackend {
                work_dir: work_dir.clone(),
                affirmative_victim_pass_with_setter: false,
            },
        )
        .unwrap();
        assert_eq!(exec_recovers_setter.report.status, "found_pair");
        assert_eq!(
            exec_recovers_setter.report.dependency_kind,
            Some(rewind_core::bisect::OrderDependencyKind::Brittle)
        );
        assert_eq!(
            exec_recovers_setter.report.state_setters,
            vec!["test_setter".to_string()]
        );

        // 4. When `test_victim` affirmatively emits a passing ASSERTION_ENTRY after `test_setter`
        //    even though `test_brittle` failed, confirms brittle `found_pair` for `test_setter`.
        let exec_affirmed = execute_bisect_order_with_backend(
            &make_args(vec!["test_brittle", "test_setter", "test_victim"]),
            &MockEarlyAbortBrittleBackend {
                work_dir,
                affirmative_victim_pass_with_setter: true,
            },
        )
        .unwrap();
        assert_eq!(exec_affirmed.report.status, "found_pair");
        assert_eq!(
            exec_affirmed.report.dependency_kind,
            Some(rewind_core::bisect::OrderDependencyKind::Brittle)
        );
        assert_eq!(
            exec_affirmed.report.state_setters,
            vec!["test_setter".to_string()]
        );
    }

    struct MockAutoContradictAndParamBackend {
        work_dir: PathBuf,
        failing_id: String,
    }

    impl WorkerAdapter for MockAutoContradictAndParamBackend {
        fn build_command(
            &self,
            req: &RunRequest,
            run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let tests: Vec<&str> = req.target.split_whitespace().collect();
            let passed = tests.len() <= 1;
            let mut events = vec![CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: String::new(),
                res: String::new(),
                detail: req.target.clone(),
            }];
            if !passed {
                events.push(CanonicalEvent {
                    step: 1,
                    t: 10,
                    tid: "T0".to_string(),
                    kind: EventKind::Step,
                    op: "ASSERTION_ENTRY".to_string(),
                    loc: String::new(),
                    res: self.failing_id.clone(),
                    detail: "AssertionError".to_string(),
                });
            }
            let events_text = serialize_events(&events)?;
            fs::write(run_dir.join("events.jsonl"), &events_text)?;
            let hash = compute_event_hash(&events_text);
            let result = WorkerResult {
                status: if passed {
                    RunStatus::Pass
                } else {
                    RunStatus::Fail
                },
                exit_code: if passed { 0 } else { 1 },
                steps: events.len() as u64,
                virtual_time_ns: 10,
                event_count: Some(events.len() as u64),
                event_hash: Some(hash),
                failure: (!passed).then(|| FailureInfo {
                    kind: "assertion_error".to_string(),
                    message: "AssertionError: generic failure".to_string(),
                    step: Some(1),
                    thread: Some("T0".to_string()),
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
            };
            fs::write(
                run_dir.join(".worker_result.json"),
                serde_json::to_string(&result)?,
            )?;
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "exit 0".to_string()],
                env: Vec::new(),
                cwd: Some(self.work_dir.clone()),
            })
        }
    }

    impl CliBackend for MockAutoContradictAndParamBackend {
        fn tool_name(&self) -> &'static str {
            "mock_auto_contradict"
        }

        fn resolve_for_check(
            &self,
            args: &CheckArgs,
            _timeout_virtual_ns: u64,
        ) -> Result<ResolvedRunContext> {
            let target = args.target.join(" ");
            Ok(ResolvedRunContext {
                runtime: RuntimeKind::Python,
                runtime_version: "3.12.0".to_string(),
                target: target.clone(),
                target_kind: "pytest".to_string(),
                preempt_on: "line".to_string(),
                inputs_hash: format!("sha256:{}", target.len()),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: args.perturbations.to_config(),
                adapter: Box::new(MockAutoContradictAndParamBackend {
                    work_dir: self.work_dir.clone(),
                    failing_id: self.failing_id.clone(),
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

    #[test]
    fn ad_rust_03_and_05_driver_validates_auto_discovery_and_pytest_paren_ids() {
        let dir = tempdir().unwrap();
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();

        // 1. AD-RUST-03: Automatic discovery (`victim: None`) where `[test_a]` passes and
        //    `[test_a, test_b]` fails with `ASSERTION_ENTRY` attributing `test_a` (not `test_b`)
        //    must return `inconclusive` and clean up ephemeral runs.
        let store_auto = dir.path().join("runs_auto");
        let args_auto = BisectOrderArgs {
            runtime: RuntimeChoice::Python,
            victim: None,
            test_order_seed: None,
            max_runs: 50,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_steps: 1000,
            timeout_virtual: "30s".to_string(),
            granularity: CliGranularity::Full,
            debug: false,
            store: Some(store_auto.clone()),
            json: false,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            perturbations: CommonPerturbationArgs::default(),
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            tests: vec![
                "test_a".to_string(),
                "test_b".to_string(),
                "test_c".to_string(),
            ],
        };
        let exec_auto = execute_bisect_order_with_backend(
            &args_auto,
            &MockAutoContradictAndParamBackend {
                work_dir: work_dir.clone(),
                failing_id: "test_a".to_string(),
            },
        )
        .unwrap();
        assert_eq!(exec_auto.report.status, "inconclusive");
        assert_eq!(exec_auto.report.victim, None);
        assert_eq!(exec_auto.report.polluter, None);
        assert!(RunStore::new(store_auto).list_runs(None, None, 50).unwrap().is_empty());

        // 2. AD-RUST-05: `extract_victim_attribution_from_store` and driver distinguish pytest
        //    parametrized IDs containing parentheses (`[case(1)]` vs `[case(2)]`).
        let case1 = "test_demo.py::test_value[case(1)]";
        let case2 = "test_demo.py::test_value[case(2)]";
        let store_py = dir.path().join("runs_py");
        let store = RunStore::new(store_py.clone());
        let (_rid, rdir) = store.allocate_run_dir("py_paren_01").unwrap();
        let evs = vec![CanonicalEvent {
            step: 1,
            t: 10,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "ASSERTION_ENTRY".to_string(),
            loc: String::new(),
            res: case1.to_string(),
            detail: "AssertionError".to_string(),
        }];
        fs::write(rdir.join("events.jsonl"), serialize_events(&evs).unwrap()).unwrap();
        let (vf_other, passed_py, failed_py) =
            extract_victim_attribution_from_store(&store, "py_paren_01", Some(case2));
        assert_eq!(vf_other, None);
        assert!(passed_py.is_empty());
        assert_eq!(failed_py, vec![case1.to_string()]);
        let (vf_same, _, _) =
            extract_victim_attribution_from_store(&store, "py_paren_01", Some(case1));
        assert_eq!(vf_same, Some(true));

        let mut args_py = args_auto;
        args_py.store = Some(store_py);
        args_py.victim = Some(case2.to_string());
        args_py.tests = vec![case1.to_string(), case2.to_string()];
        let exec_py = execute_bisect_order_with_backend(
            &args_py,
            &MockAutoContradictAndParamBackend {
                work_dir,
                failing_id: case1.to_string(),
            },
        )
        .unwrap();
        assert_eq!(exec_py.report.status, "inconclusive");
        assert_eq!(exec_py.report.polluter, None);
    }

    struct MockAutoPassedVictimBackend {
        work_dir: PathBuf,
    }

    impl WorkerAdapter for MockAutoPassedVictimBackend {
        fn build_command(
            &self,
            req: &RunRequest,
            run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let tests: Vec<&str> = req.target.split_whitespace().collect();
            let passed = tests.len() <= 1;
            let mut events = vec![CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: String::new(),
                res: String::new(),
                detail: req.target.clone(),
            }];
            for (idx, t) in tests.iter().enumerate() {
                events.push(CanonicalEvent {
                    step: (idx + 1) as u64,
                    t: ((idx + 1) * 10) as u64,
                    tid: "T0".to_string(),
                    kind: EventKind::Step,
                    op: "ASSERTION_ENTRY".to_string(),
                    loc: String::new(),
                    res: (*t).to_string(),
                    detail: String::new(),
                });
            }
            let events_text = serialize_events(&events)?;
            fs::write(run_dir.join("events.jsonl"), &events_text)?;
            let hash = compute_event_hash(&events_text);
            let result = WorkerResult {
                status: if passed {
                    RunStatus::Pass
                } else {
                    RunStatus::Fail
                },
                exit_code: if passed { 0 } else { 1 },
                steps: events.len() as u64,
                virtual_time_ns: 10,
                event_count: Some(events.len() as u64),
                event_hash: Some(hash),
                failure: (!passed).then(|| FailureInfo {
                    kind: "runtime_error".to_string(),
                    message: "RuntimeError: teardown crashed after tests passed".to_string(),
                    step: Some(events.len() as u64),
                    thread: Some("T0".to_string()),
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
            };
            fs::write(
                run_dir.join(".worker_result.json"),
                serde_json::to_string(&result)?,
            )?;
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "exit 0".to_string()],
                env: Vec::new(),
                cwd: Some(self.work_dir.clone()),
            })
        }
    }

    impl CliBackend for MockAutoPassedVictimBackend {
        fn tool_name(&self) -> &'static str {
            "mock_auto_passed_victim"
        }

        fn resolve_for_check(
            &self,
            args: &CheckArgs,
            _timeout_virtual_ns: u64,
        ) -> Result<ResolvedRunContext> {
            let target = args.target.join(" ");
            Ok(ResolvedRunContext {
                runtime: RuntimeKind::Python,
                runtime_version: "3.12.0".to_string(),
                target: target.clone(),
                target_kind: "pytest".to_string(),
                preempt_on: "line".to_string(),
                inputs_hash: format!("sha256:{}", target.len()),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: args.perturbations.to_config(),
                adapter: Box::new(MockAutoPassedVictimBackend {
                    work_dir: self.work_dir.clone(),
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

    #[test]
    fn ae_rust_02_driver_carries_passed_tests_in_auto_discovery_and_prevents_false_found_pair() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("runs");
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();

        let store = RunStore::new(store_path.clone());
        let (_rid, rdir) = store.allocate_run_dir("auto_passed_01").unwrap();
        let evs = vec![
            CanonicalEvent {
                step: 1,
                t: 10,
                tid: "T0".to_string(),
                kind: EventKind::Step,
                op: "ASSERTION_ENTRY".to_string(),
                loc: String::new(),
                res: "test_a".to_string(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 2,
                t: 20,
                tid: "T0".to_string(),
                kind: EventKind::Step,
                op: "ASSERTION_ENTRY".to_string(),
                loc: String::new(),
                res: "test_victim".to_string(),
                detail: String::new(),
            },
        ];
        fs::write(rdir.join("events.jsonl"), serialize_events(&evs).unwrap()).unwrap();
        let (vf, passed, failed) =
            extract_victim_attribution_from_store(&store, "auto_passed_01", None);
        assert_eq!(vf, None);
        assert_eq!(
            passed,
            vec!["test_a".to_string(), "test_victim".to_string()]
        );
        assert!(failed.is_empty());

        let args = BisectOrderArgs {
            runtime: RuntimeChoice::Python,
            victim: None,
            test_order_seed: None,
            max_runs: 50,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_steps: 1000,
            timeout_virtual: "30s".to_string(),
            granularity: CliGranularity::Full,
            debug: false,
            store: Some(store_path.clone()),
            json: false,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            perturbations: CommonPerturbationArgs::default(),
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            tests: vec!["test_a".to_string(), "test_victim".to_string()],
        };
        let exec = execute_bisect_order_with_backend(
            &args,
            &MockAutoPassedVictimBackend { work_dir },
        )
        .unwrap();
        assert_eq!(exec.report.status, "inconclusive");
        assert_eq!(exec.report.victim, None);
        assert_eq!(exec.report.polluter, None);
        assert!(exec.report.minimal_order.is_empty());
        assert!(RunStore::new(store_path).list_runs(None, None, 50).unwrap().is_empty());
    }

    struct MockClassVictimPartialMethodBackend {
        work_dir: PathBuf,
    }

    impl WorkerAdapter for MockClassVictimPartialMethodBackend {
        fn build_command(
            &self,
            req: &RunRequest,
            run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let tests: Vec<&str> = req.target.split_whitespace().collect();
            let has_bystander = tests.iter().any(|t| *t == "com.example.BystanderTest");
            let mut events = vec![CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: String::new(),
                res: String::new(),
                detail: req.target.clone(),
            }];
            if has_bystander {
                events.push(CanonicalEvent {
                    step: 1,
                    t: 10,
                    tid: "T0".to_string(),
                    kind: EventKind::Step,
                    op: "ASSERTION_ENTRY".to_string(),
                    loc: String::new(),
                    res: "com.example.BystanderTest#testOther".to_string(),
                    detail: "AssertionError".to_string(),
                });
            }
            // Simulate class-level `ExampleTest` where `alwaysPass` passed with ASSERTION_ENTRY,
            // while `alwaysFail` threw a non-assertion RuntimeException (so no ASSERTION_ENTRY).
            events.push(CanonicalEvent {
                step: 2,
                t: 20,
                tid: "T0".to_string(),
                kind: EventKind::Step,
                op: "ASSERTION_ENTRY".to_string(),
                loc: String::new(),
                res: "com.example.ExampleTest#alwaysPass".to_string(),
                detail: String::new(),
            });
            let events_text = serialize_events(&events)?;
            fs::write(run_dir.join("events.jsonl"), &events_text)?;
            let hash = compute_event_hash(&events_text);
            let result = WorkerResult {
                status: RunStatus::Fail,
                exit_code: 1,
                steps: events.len() as u64,
                virtual_time_ns: 20,
                event_count: Some(events.len() as u64),
                event_hash: Some(hash),
                failure: Some(FailureInfo {
                    kind: "runtime_error".to_string(),
                    message: "RuntimeException: alwaysFail crashed".to_string(),
                    step: Some(2),
                    thread: Some("T0".to_string()),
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
            };
            fs::write(
                run_dir.join(".worker_result.json"),
                serde_json::to_string(&result)?,
            )?;
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "exit 0".to_string()],
                env: Vec::new(),
                cwd: Some(self.work_dir.clone()),
            })
        }
    }

    impl CliBackend for MockClassVictimPartialMethodBackend {
        fn tool_name(&self) -> &'static str {
            "mock_class_victim_partial"
        }

        fn resolve_for_check(
            &self,
            args: &CheckArgs,
            _timeout_virtual_ns: u64,
        ) -> Result<ResolvedRunContext> {
            let target = args.target.join(" ");
            Ok(ResolvedRunContext {
                runtime: RuntimeKind::Jvm,
                runtime_version: "21.0.5".to_string(),
                target: target.clone(),
                target_kind: "junit".to_string(),
                preempt_on: "line".to_string(),
                inputs_hash: format!("sha256:{}", target.len()),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: args.perturbations.to_config(),
                adapter: Box::new(MockClassVictimPartialMethodBackend {
                    work_dir: self.work_dir.clone(),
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

    #[test]
    fn af_rust_03_driver_preserves_none_for_class_level_victim_with_partial_passing_method() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("runs");
        let work_dir = dir.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();

        let store = RunStore::new(store_path.clone());
        let cls = "com.example.ExampleTest";
        let m_pass = "com.example.ExampleTest#alwaysPass";
        let (_rid, rdir) = store.allocate_run_dir("cls_partial_01").unwrap();
        let evs = vec![CanonicalEvent {
            step: 1,
            t: 10,
            tid: "T0".to_string(),
            kind: EventKind::Step,
            op: "ASSERTION_ENTRY".to_string(),
            loc: String::new(),
            res: m_pass.to_string(),
            detail: String::new(),
        }];
        fs::write(rdir.join("events.jsonl"), serialize_events(&evs).unwrap()).unwrap();

        // Failing aggregate run with only `ExampleTest#alwaysPass` in events.jsonl -> None.
        let (vf_fail, passed, failed) = extract_victim_attribution_from_store_with_outcome(
            &store,
            "cls_partial_01",
            Some(cls),
            Some(false),
        );
        assert_eq!(vf_fail, None);
        assert_eq!(passed, vec![m_pass.to_string()]);
        assert!(failed.is_empty());

        // Passing aggregate run with `ExampleTest#alwaysPass` -> Some(false).
        let (vf_pass, _, _) = extract_victim_attribution_from_store_with_outcome(
            &store,
            "cls_partial_01",
            Some(cls),
            Some(true),
        );
        assert_eq!(vf_pass, Some(false));

        // End-to-end driver must return `inconclusive` (not false `found_pair(Brittle)`).
        let args = BisectOrderArgs {
            runtime: RuntimeChoice::Jvm,
            victim: Some(cls.to_string()),
            test_order_seed: None,
            max_runs: 50,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_steps: 1000,
            timeout_virtual: "30s".to_string(),
            granularity: CliGranularity::Full,
            debug: false,
            store: Some(store_path),
            json: false,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            perturbations: CommonPerturbationArgs::default(),
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            tests: vec!["com.example.BystanderTest".to_string(), cls.to_string()],
        };
        let exec = execute_bisect_order_with_backend(
            &args,
            &MockClassVictimPartialMethodBackend { work_dir },
        )
        .unwrap();
        assert_eq!(exec.report.status, "inconclusive");
        assert_eq!(exec.report.dependency_kind, None);
        assert!(exec.report.state_setters.is_empty());
    }
}
