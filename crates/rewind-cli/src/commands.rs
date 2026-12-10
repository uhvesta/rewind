use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg, store_flag};
use anyhow::{bail, Result};
use clap::{Args, Subcommand, ValueEnum};
use rewind_cli_common::cli::{
    CheckArgs, EventsArgs, ForkArgs, ForkSweepArgs, LsArgs, ReplayArgs,
};
use rewind_cli_common::commands::{
    execute_check_with_backend, execute_fork_sweep_with_backend, execute_fork_with_backend,
    execute_replay_with_backend, flush_ignoring_broken_pipe, write_line_ignoring_broken_pipe,
    CheckOutcome, CliBackend, ForkOutcome, ForkSweepOutcome, ReplayOutcome,
};
use rewind_core::events::format_event_summary;
use rewind_core::gradle::{
    run_gradle_check_build, run_gradle_diagnose_with_log, GradleCheckBuildParams,
    GradleDiagnoseParams,
};
use rewind_core::log_signatures::SignatureCategory;
use rewind_core::schema::{CanonicalEvent, EventKind, RunRecord, RunStatus, RuntimeKind};
use rewind_core::store::{list_runs_across_stores, resolve_store_for_run};
use rewind_core::where_state::reconstruct_where_from_store;
use rewindjvm_cli::{JvmBackend, JvmCliExtra};
use rewindpy_cli::{PythonBackend, PythonCliExtra};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum RuntimeChoice {
    #[default]
    Auto,
    Jvm,
    Python,
}

#[derive(Clone, Debug, Args)]
pub struct DiagnoseArgs {
    /// Project root directory to inspect (defaults to current directory).
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Optional explicit path to `failure-report.json`.
    #[arg(long, value_name = "PATH")]
    pub report: Option<PathBuf>,

    /// Optional Gradle build/console log file to classify `[infra]` vs `[code]` signatures.
    #[arg(long, value_name = "PATH")]
    pub log: Option<PathBuf>,

    /// Maximum stack frames per failure.
    #[arg(long, default_value_t = 15, value_name = "N")]
    pub max_stack_frames: usize,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Args)]
pub struct UnifiedCheckArgs {
    /// Target runtime (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    #[command(flatten)]
    pub check: CheckArgs,

    #[command(flatten)]
    pub jvm: JvmCliExtra,

    #[command(flatten)]
    pub python: PythonCliExtra,
}

#[derive(Clone, Debug, Args)]
pub struct WhereArgs {
    /// Run ID or unique prefix (>= 4 chars).
    pub run_id: String,

    /// Step number to reconstruct state at (defaults to failure step / final step).
    #[arg(long, value_name = "N")]
    pub step: Option<u64>,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Half-window around `step` for surrounding events (default: 5).
    #[arg(long, default_value_t = 5, value_name = "N")]
    pub context_window: u64,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Args)]
pub struct UnifiedReplayArgs {
    /// Override runtime (`auto` infers from recorded `run.json`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    #[command(flatten)]
    pub replay: ReplayArgs,

    #[command(flatten)]
    pub jvm: JvmCliExtra,

    #[command(flatten)]
    pub python: PythonCliExtra,
}

#[derive(Clone, Debug, Args)]
pub struct UnifiedForkArgs {
    /// Override runtime (`auto` infers from parent `run.json`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    #[command(flatten)]
    pub fork: ForkArgs,

    #[command(flatten)]
    pub jvm: JvmCliExtra,

    #[command(flatten)]
    pub python: PythonCliExtra,
}

#[derive(Clone, Debug, Args)]
pub struct UnifiedForkSweepArgs {
    /// Override runtime (`auto` infers from parent `run.json`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    #[command(flatten)]
    pub sweep: ForkSweepArgs,

    #[command(flatten)]
    pub jvm: JvmCliExtra,

    #[command(flatten)]
    pub python: PythonCliExtra,
}

#[derive(Clone, Debug, Args)]
pub struct CheckBuildArgs {
    /// Gradle project root containing `./gradlew` (defaults to `.`).
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Number of task-order seeds to execute.
    #[arg(long, default_value_t = 10, value_name = "N")]
    pub seeds: u64,

    /// Starting task-order seed.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub base_seed: u64,

    /// Relative output file path(s) to SHA-256 hash after each seed.
    #[arg(long = "output-file", value_name = "PATH")]
    pub output_files: Vec<String>,

    /// Additional Gradle CLI argument(s) passed to `./gradlew`.
    #[arg(long = "gradle-arg", value_name = "ARG")]
    pub gradle_args: Vec<String>,

    /// Stop early on first pass/fail or output hash conflict.
    #[arg(long)]
    pub stop_on_conflict: bool,

    /// Use deterministic pairwise covering task-order generation.
    #[arg(long)]
    pub pairwise: bool,

    /// Execute seeds concurrently in isolated copy-on-write workspace clones when `--jobs > 1`.
    #[arg(long)]
    pub parallel_clones: bool,

    /// Parallel worker job count when `--parallel-clones` is enabled.
    #[arg(long, value_name = "N")]
    pub jobs: Option<usize>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Gradle task(s) to execute (e.g. `check` or `:sub-a:gen :sub-b:use`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "TASKS")]
    pub tasks: Vec<String>,
}

#[derive(Clone, Debug, Args)]
pub struct JvmNamespaceArgs {
    #[command(flatten)]
    pub extra: JvmCliExtra,

    #[command(subcommand)]
    pub command: RuntimeSubcommand,
}

#[derive(Clone, Debug, Args)]
pub struct PyNamespaceArgs {
    #[command(flatten)]
    pub extra: PythonCliExtra,

    #[command(subcommand)]
    pub command: RuntimeSubcommand,
}

#[derive(Clone, Debug, Subcommand)]
pub enum RuntimeSubcommand {
    /// Run deterministic schedules and analyze any failure.
    Check(CheckArgs),
    /// Replay a recorded run and verify exact eventHash parity.
    Replay(ReplayArgs),
    /// Replay through a step, then explore a new schedule from there.
    Fork(ForkArgs),
    /// Sweep fork steps across `[from, to]` to surface suffix failures.
    ForkSweep(ForkSweepArgs),
    /// Reconstruct thread/lock/blocked/sleeping state at a step.
    Where(WhereArgs),
    /// Inspect canonical events recorded for a run.
    Events(EventsArgs),
    /// List recorded runs across Rewind stores.
    Ls(LsArgs),
}

pub fn infer_check_runtime(
    choice: RuntimeChoice,
    targets: &[String],
    jvm: &JvmCliExtra,
    python: &PythonCliExtra,
    cwd: &Path,
) -> RuntimeKind {
    match choice {
        RuntimeChoice::Jvm => return RuntimeKind::Jvm,
        RuntimeChoice::Python => return RuntimeKind::Python,
        RuntimeChoice::Auto => {}
    }

    if let Some(first) = targets.first() {
        if first.ends_with(".py") || first.contains(".py::") || first.contains("::") {
            return RuntimeKind::Python;
        }
        if first.contains('#') {
            return RuntimeKind::Jvm;
        }
    }

    if jvm.cp.is_some() || jvm.junit || jvm.agent_jar.is_some() || !jvm.jvm_args.is_empty() {
        return RuntimeKind::Jvm;
    }
    if python.python.is_some()
        || python.venv.is_some()
        || !matches!(python.runner, rewindpy_cli::project::RunnerMode::Auto)
        || !matches!(python.preempt_on, rewindpy_cli::project::PreemptOn::SharedOp)
    {
        return RuntimeKind::Python;
    }

    if cwd.join("pyproject.toml").is_file() {
        RuntimeKind::Python
    } else {
        RuntimeKind::Jvm
    }
}

pub fn handle_diagnose(args: &DiagnoseArgs) -> Result<i32> {
    let params = GradleDiagnoseParams {
        project_dir: Some(args.dir.to_string_lossy().into_owned()),
        report_path: args
            .report
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        max_stack_frames: args.max_stack_frames,
    };
    let report = run_gradle_diagnose_with_log(&params, args.log.as_deref())?;

    let mut next = Vec::new();
    let dir_arg = if args.dir == Path::new(".") {
        String::new()
    } else {
        format!(" --dir {}", shell_quote_arg(&args.dir.to_string_lossy()))
    };

    for ft in &report.failed_tests {
        let target = format!("{}#{}", ft.class_name, ft.method_name);
        next.push(format!(
            "rewind check --runtime jvm --junit --seeds 50 -- {}",
            shell_quote_arg(&target)
        ));
    }

    for action in &report.next_actions {
        if action.tool == "rewind_gradle_check_build" {
            if let Some(tasks) = action.args.get("tasks").and_then(|v| v.as_array()) {
                let task_list: Vec<String> = tasks
                    .iter()
                    .filter_map(|t| t.as_str())
                    .map(shell_quote_arg)
                    .collect();
                if !task_list.is_empty() {
                    next.push(format!(
                        "rewind check-build{dir_arg} --seeds 10 -- {}",
                        task_list.join(" ")
                    ));
                }
            }
        }
    }

    for fc in &report.failure_classifications {
        for cmd in &fc.next_commands {
            if !next.contains(cmd) {
                next.push(cmd.clone());
            }
        }
    }

    if next.is_empty() {
        next.push("rewind ls".to_string());
    }

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if args.json {
        let val = attach_next_json(serde_json::to_value(&report)?, next);
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!(
                "diagnose: status={} (report_found={}, xml_files_scanned={})",
                report.status, report.report_found, report.xml_files_scanned
            ),
        )?;
        if let Some(kind) = &report.kind {
            write_line_ignoring_broken_pipe(&mut out, format_args!("kind: {kind}"))?;
        }
        if !report.failed_tasks.is_empty() {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!("failed tasks ({}):", report.failed_tasks.len()),
            )?;
            for task in &report.failed_tasks {
                let msg = task.message.as_deref().unwrap_or("");
                if msg.is_empty() {
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!("  - {}", task.task_path),
                    )?;
                } else {
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!("  - {}: {msg}", task.task_path),
                    )?;
                }
            }
        }
        if !report.failed_tests.is_empty() {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!("failed tests ({}):", report.failed_tests.len()),
            )?;
            for ft in &report.failed_tests {
                let msg = ft.message.as_deref().unwrap_or("");
                let task = ft.task_path.as_deref().unwrap_or("");
                let prefix = if task.is_empty() {
                    String::new()
                } else {
                    format!("[{task}] ")
                };
                if msg.is_empty() {
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!("  - {prefix}{}#{}", ft.class_name, ft.method_name),
                    )?;
                } else {
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!("  - {prefix}{}#{}: {msg}", ft.class_name, ft.method_name),
                    )?;
                }
            }
        }
        if !report.failure_classifications.is_empty() {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!(
                    "failure classifications ({}):",
                    report.failure_classifications.len()
                ),
            )?;
            for fc in &report.failure_classifications {
                let cat = match fc.category {
                    SignatureCategory::Infra => "infra",
                    SignatureCategory::Code => "code",
                };
                write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!("  - [{cat}] {}: {}", fc.label, fc.remediation),
                )?;
                if !fc.matched_text.is_empty() {
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!("    matched ({}): {}", fc.source, fc.matched_text),
                    )?;
                }
            }
        }
        if report.failed_tasks.is_empty()
            && report.failed_tests.is_empty()
            && report.failure_classifications.is_empty()
        {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!("no failing tasks or tests found in {}", report.project_dir),
            )?;
        }
        print_next_pointers(&mut out, &next)?;
    }
    flush_ignoring_broken_pipe(&mut out)?;
    Ok(0)
}

pub fn handle_check_unified(args: &UnifiedCheckArgs) -> Result<i32> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let runtime = infer_check_runtime(
        args.runtime,
        &args.check.target,
        &args.jvm,
        &args.python,
        &cwd,
    );
    match runtime {
        RuntimeKind::Jvm => {
            let backend = JvmBackend {
                extra: args.jvm.clone(),
            };
            run_check_and_print(&args.check, &backend, RuntimeKind::Jvm)
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: args.python.clone(),
            };
            run_check_and_print(&args.check, &backend, RuntimeKind::Python)
        }
    }
}

pub fn run_check_and_print(
    args: &CheckArgs,
    backend: &dyn CliBackend,
    runtime: RuntimeKind,
) -> Result<i32> {
    let outcome = execute_check_with_backend(args, backend)?;
    let failed_count = outcome.batch.failed_runs.len();
    let next = build_check_next_pointers(&outcome, args.store.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_unified_check_output(&outcome, runtime, &next, args.json, &mut out)?;
    Ok(if failed_count == 0 { 0 } else { 1 })
}

fn build_check_next_pointers(outcome: &CheckOutcome, store: Option<&Path>) -> Vec<String> {
    let sflag = store_flag(store);
    if let Some(fail_rec) = outcome.batch.failed_runs.first() {
        let step = outcome
            .analysis
            .as_ref()
            .and_then(|a| a.deciding_step)
            .or_else(|| fail_rec.failure.as_ref().and_then(|f| f.step))
            .unwrap_or(fail_rec.steps);
        let from = step.saturating_sub(10);
        let to = step.saturating_add(10);
        vec![
            format!("rewind where {} --step {step}{sflag}", fail_rec.run_id),
            format!(
                "rewind events {} --from {from} --to {to}{sflag}",
                fail_rec.run_id
            ),
            format!("rewind replay {}{sflag}", fail_rec.run_id),
            format!("rewind fork {} {step}{sflag}", fail_rec.run_id),
            format!("rewind confirm {}{sflag}", fail_rec.run_id),
            format!("rewind cluster{sflag}"),
        ]
    } else {
        vec![format!("rewind ls{sflag}")]
    }
}

fn write_check_strategy_and_cluster_summaries(
    outcome: &CheckOutcome,
    out: &mut impl Write,
) -> Result<bool> {
    let mut keep = true;
    if let Some(ex) = &outcome.exhaustive {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "exhaustive: max_preemptions={} explored={} pruned_equivalent={} pruned_preemption_bound={} exhaustive_proven={}",
                ex.max_preemptions,
                ex.explored,
                ex.pruned_equivalent,
                ex.pruned_preemption_bound,
                ex.exhaustive_proven,
            ),
        )?;
    }
    if keep {
        if let Some(gd) = &outcome.guided {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "guided: unique_edges={} (read_from={}, lock_order={}, sync_handoff={}) corpus_size={}",
                    gd.unique_edges,
                    gd.read_from_edges,
                    gd.lock_order_edges,
                    gd.sync_handoff_edges,
                    gd.corpus_size,
                ),
            )?;
        }
    }
    if keep {
        if let Some(cl) = &outcome.clustering {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("clustering: {}", cl.summary),
            )?;
            if keep {
                if let Some(top) = cl.ordering_predicates.first() {
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!(
                            "top ordering predicate: {} before {} (score={:.3}, P(fail|order)={:.2} vs {:.2}, support={})",
                            top.site_a,
                            top.site_b,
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
    Ok(keep)
}

fn write_unified_check_output(
    outcome: &CheckOutcome,
    runtime: RuntimeKind,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    let total = outcome.batch.records.len();
    let distinct = outcome.distinct_schedules;
    let failed_count = outcome.batch.failed_runs.len();
    let passed_count = total - failed_count;
    let first_failure = outcome.batch.failed_runs.first();
    let has_non_replayable = outcome.batch.failed_runs.iter().any(|r| !r.is_replayable())
        || outcome.batch.records.iter().any(|r| !r.is_replayable());
    let non_replayable_note = if has_non_replayable {
        " (non-replayable: unmanaged block)"
    } else {
        ""
    };

    if json_mode {
        let val = json!({
            "runtime": runtime.to_string(),
            "totalSchedules": total,
            "distinctSchedules": distinct,
            "passed": passed_count,
            "failed": failed_count,
            "firstFailure": first_failure,
            "analysis": outcome.analysis.as_ref(),
            "exhaustive": outcome.exhaustive.as_ref(),
            "guided": outcome.guided.as_ref(),
            "clustering": outcome.clustering.as_ref(),
            "retainedPassing": &outcome.batch.retained_passing,
            "failedRuns": &outcome.batch.failed_runs,
            "next": next,
        });
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else if let Some(fail_rec) = first_failure {
        let mut keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{total} schedules ({distinct} distinct, {runtime}): {passed_count} passed, {failed_count} failed (first failure: seed {}, run {}){non_replayable_note}",
                fail_rec.seed, fail_rec.run_id
            ),
        )?;
        if keep {
            if let Some(failure) = &fail_rec.failure {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("failure [{}]: {}", failure.kind, failure.message),
                )?;
                if keep {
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
                        keep = write_line_ignoring_broken_pipe(
                            out,
                            format_args!("deadlock cycle: {}", chain.join(" -> ")),
                        )?;
                    }
                }
            }
        }
        if keep {
            if let Some(an) = &outcome.analysis {
                if let Some(ds) = an.deciding_step {
                    if let Some(ev) = &an.deciding_event {
                        let loc = if ev.loc.is_empty() { "<unknown>" } else { &ev.loc };
                        let detail = if ev.detail.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", ev.detail)
                        };
                        keep = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "step {} decides it: {} at {} {}{}",
                                ds, ev.tid, loc, ev.op, detail
                            ),
                        )?;
                    } else {
                        keep = write_line_ignoring_broken_pipe(
                            out,
                            format_args!("step {ds} decides it"),
                        )?;
                    }
                } else if let Some((lo, hi)) = an.deciding_range {
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("steps {lo}..={hi} decide it"),
                    )?;
                }
                if keep {
                    if let Some(div) = &an.first_divergence {
                        keep = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "first divergence from passing run {} at step {}: expected [{}], actual [{}]",
                                div.passing_run_id, div.step, div.expected, div.actual
                            ),
                        )?;
                    }
                }
                if keep {
                    if let (Some(pid), Some(pstep)) =
                        (&an.passing_fork_run_id, an.passing_fork_step)
                    {
                        keep = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "passing fork at step {pstep}: run {pid} (rewind fork {} {pstep})",
                                fail_rec.run_id
                            ),
                        )?;
                    }
                }
            }
        }
        if keep {
            keep = write_check_strategy_and_cluster_summaries(outcome, out)?;
        }
        if keep {
            print_next_pointers(out, next)?;
        }
    } else {
        let mut keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{total} schedules ({distinct} distinct, {runtime}): {passed_count} passed, 0 failed{non_replayable_note}"
            ),
        )?;
        if keep {
            keep = write_check_strategy_and_cluster_summaries(outcome, out)?;
        }
        if keep {
            print_next_pointers(out, next)?;
        }
    }

    flush_ignoring_broken_pipe(out)
}

pub fn handle_where(args: &WhereArgs) -> Result<i32> {
    let (store, rec, _run_dir, store_dir) =
        resolve_store_for_run(&args.run_id, args.store.as_deref(), None)?;

    let step = args.step.unwrap_or_else(|| {
        rec.failure
            .as_ref()
            .and_then(|f| f.step.or_else(|| f.divergence.as_ref().map(|d| d.step)))
            .unwrap_or(rec.steps)
    });

    let snap = reconstruct_where_from_store(&store, &rec.run_id, step, args.context_window)?;
    let sflag = store_flag(args.store.as_deref());
    let from = step.saturating_sub(10);
    let to = step.saturating_add(10);
    let next = vec![
        format!("rewind events {} --from {from} --to {to}{sflag}", rec.run_id),
        format!("rewind fork {} {step}{sflag}", rec.run_id),
        format!("rewind replay {}{sflag}", rec.run_id),
    ];

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if args.json {
        let mut val = serde_json::to_value(&snap)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(store_dir.to_string_lossy().into_owned()),
            );
        }
        let val = attach_next_json(val, next);
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!(
                "run {} ({}) status={} step={}/{} t={}ns active={}",
                snap.run_id,
                snap.target,
                snap.run_status,
                snap.step,
                snap.max_step,
                snap.virtual_time_ns,
                snap.active_thread.as_deref().unwrap_or("<none>")
            ),
        )?;
        if let Some(ev) = &snap.event_at_step {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!("at step {}: {}", ev.step, format_event_summary(ev)),
            )?;
        }
        if !snap.threads.is_empty() {
            write_line_ignoring_broken_pipe(&mut out, format_args!("threads ({}):", snap.threads.len()))?;
            for (tid, st) in &snap.threads {
                let held = if st.held_resources.is_empty() {
                    String::new()
                } else {
                    format!(" holds=[{}]", st.held_resources.join(","))
                };
                let waiting = match &st.waiting_on {
                    Some(w) => format!(" waiting_on={w}"),
                    None => String::new(),
                };
                let loc = if st.last_loc.is_empty() {
                    "<unknown>"
                } else {
                    &st.last_loc
                };
                write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!(
                        "  {tid}: {:?}{}{}, op={} loc={loc}",
                        st.state, held, waiting, st.last_op
                    ),
                )?;
            }
        }
        if !snap.surrounding_events.is_empty() {
            write_line_ignoring_broken_pipe(&mut out, format_args!("surrounding events:"))?;
            for ev in &snap.surrounding_events {
                let marker = if ev.step == snap.step { ">" } else { " " };
                write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!(
                        "{marker} {:>6} t={:<10} {}",
                        ev.step,
                        ev.t,
                        format_event_summary(ev)
                    ),
                )?;
            }
        }
        if let Some(failure) = &snap.failure {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!("failure [{}]: {}", failure.kind, failure.message),
            )?;
        }
        print_next_pointers(&mut out, &next)?;
    }

    flush_ignoring_broken_pipe(&mut out)
        .map(|()| 0)
}

pub fn handle_events_unified(args: &EventsArgs) -> Result<i32> {
    let (store, rec, run_dir, store_dir) =
        resolve_store_for_run(&args.run_id, args.store.as_deref(), None)?;

    let kind_filter = match &args.kind {
        Some(k) => match EventKind::from_str_name(k) {
            Some(parsed) => Some(parsed),
            None => bail!("unknown event kind '{k}'"),
        },
        None => None,
    };

    let (events, _) = store.read_run_events(&run_dir)?;
    let filtered: Vec<CanonicalEvent> = events
        .into_iter()
        .filter(|ev| {
            if let Some(from) = args.from {
                if ev.step < from {
                    return false;
                }
            }
            if let Some(to) = args.to {
                if ev.step > to {
                    return false;
                }
            }
            if let Some(ref tid) = args.thread {
                if &ev.tid != tid {
                    return false;
                }
            }
            if let Some(kind) = kind_filter {
                if ev.kind != kind {
                    return false;
                }
            }
            true
        })
        .collect();

    let focus_step = filtered
        .last()
        .map(|ev| ev.step)
        .or(args.from)
        .or_else(|| rec.failure.as_ref().and_then(|f| f.step))
        .unwrap_or(rec.steps);
    let sflag = store_flag(args.store.as_deref());
    let next = vec![format!(
        "rewind where {} --step {focus_step}{sflag}",
        rec.run_id
    )];

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if args.json {
        let val = json!({
            "runId": rec.run_id,
            "storeDir": store_dir.to_string_lossy(),
            "count": filtered.len(),
            "events": filtered,
            "next": next,
        });
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        for ev in &filtered {
            if !write_line_ignoring_broken_pipe(
                &mut out,
                format_args!("{:>6} t={:<10} {}", ev.step, ev.t, format_event_summary(ev)),
            )? {
                break;
            }
        }
        print_next_pointers(&mut out, &next)?;
    }

    flush_ignoring_broken_pipe(&mut out)?;
    Ok(0)
}

pub fn handle_replay_unified(args: &UnifiedReplayArgs) -> Result<i32> {
    let (store, parent, parent_dir, _) =
        resolve_store_for_run(&args.replay.run_id, args.replay.store.as_deref(), None)?;
    let runtime = match args.runtime {
        RuntimeChoice::Auto => parent.runtime,
        RuntimeChoice::Jvm => RuntimeKind::Jvm,
        RuntimeChoice::Python => RuntimeKind::Python,
    };

    let outcome = match runtime {
        RuntimeKind::Jvm => {
            let backend = JvmBackend {
                extra: args.jvm.clone(),
            };
            execute_replay_with_backend(&args.replay, &backend, &store, &parent, parent_dir)?
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: args.python.clone(),
            };
            execute_replay_with_backend(&args.replay, &backend, &store, &parent, parent_dir)?
        }
    };

    finish_replay(&outcome, args.replay.store.as_deref(), args.replay.json)
}

pub fn handle_replay_with_backend(
    args: &ReplayArgs,
    backend: &dyn CliBackend,
) -> Result<i32> {
    let (store, parent, parent_dir, _) =
        resolve_store_for_run(&args.run_id, args.store.as_deref(), None)?;
    let outcome = execute_replay_with_backend(args, backend, &store, &parent, parent_dir)?;
    finish_replay(&outcome, args.store.as_deref(), args.json)
}

fn finish_replay(outcome: &ReplayOutcome, store_arg: Option<&Path>, json_mode: bool) -> Result<i32> {
    let rec = &outcome.run;
    let identical = outcome.identical;
    let sflag = store_flag(store_arg);

    let next = if identical {
        let step = outcome.parent_failure_step.unwrap_or(rec.steps);
        vec![
            format!("rewind where {} --step {step}{sflag}", outcome.parent_run_id),
            format!("rewind fork {} {step}{sflag}", outcome.parent_run_id),
        ]
    } else if rec.status == RunStatus::Divergence {
        let div_step = rec
            .failure
            .as_ref()
            .and_then(|f| f.divergence.as_ref())
            .map(|d| d.step)
            .unwrap_or(rec.steps);
        let from = div_step.saturating_sub(10);
        let to = div_step.saturating_add(10);
        vec![
            format!("rewind where {} --step {div_step}{sflag}", rec.run_id),
            format!("rewind events {} --from {from} --to {to}{sflag}", rec.run_id),
        ]
    } else {
        vec![format!("rewind where {} --step {}{sflag}", rec.run_id, rec.steps)]
    };

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let non_replayable_note =
        if !rec.is_replayable() || outcome.parent_replayable == Some(false) {
            " (non-replayable: unmanaged block)"
        } else {
            ""
        };
    if json_mode {
        let val = json!({
            "identical": identical,
            "parentRunId": outcome.parent_run_id,
            "storeDir": outcome.store_dir.to_string_lossy(),
            "run": rec,
            "next": next,
        });
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        if identical {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!(
                    "identical: {} events over {} steps (run {}, {}){non_replayable_note}",
                    rec.event_count, rec.steps, rec.run_id, rec.event_hash
                ),
            )?;
        } else if rec.status == RunStatus::Divergence {
            if let Some(div) = rec.failure.as_ref().and_then(|f| f.divergence.as_ref()) {
                write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!(
                        "divergence at step {} (run {}): expected [{}], actual [{}]{non_replayable_note}",
                        div.step, rec.run_id, div.expected, div.actual
                    ),
                )?;
            } else {
                write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!("divergence detected (run {}){non_replayable_note}", rec.run_id),
                )?;
            }
        } else if let Some(failure) = &rec.failure {
            eprintln!(
                "replay error (run {}): {}{non_replayable_note}",
                rec.run_id, failure.message
            );
        } else if !non_replayable_note.is_empty() {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!("replay status {} (run {}){non_replayable_note}", rec.status, rec.run_id),
            )?;
        }
        print_next_pointers(&mut out, &next)?;
    }
    flush_ignoring_broken_pipe(&mut out)?;

    if identical {
        Ok(0)
    } else if rec.status == RunStatus::Divergence {
        Ok(2)
    } else {
        Ok(1)
    }
}

pub fn handle_fork_unified(args: &UnifiedForkArgs) -> Result<i32> {
    let from_step = args.fork.resolve_from_step()?;
    let (store, parent, parent_dir, _) =
        resolve_store_for_run(&args.fork.run_id, args.fork.store.as_deref(), None)?;
    let runtime = match args.runtime {
        RuntimeChoice::Auto => parent.runtime,
        RuntimeChoice::Jvm => RuntimeKind::Jvm,
        RuntimeChoice::Python => RuntimeKind::Python,
    };

    let outcome = match runtime {
        RuntimeKind::Jvm => {
            let backend = JvmBackend {
                extra: args.jvm.clone(),
            };
            execute_fork_with_backend(&args.fork, &backend, &store, &parent, parent_dir, from_step)?
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: args.python.clone(),
            };
            execute_fork_with_backend(&args.fork, &backend, &store, &parent, parent_dir, from_step)?
        }
    };

    finish_fork(&outcome, args.fork.store.as_deref(), args.fork.json)
}

pub fn handle_fork_with_backend(args: &ForkArgs, backend: &dyn CliBackend) -> Result<i32> {
    let from_step = args.resolve_from_step()?;
    let (store, parent, parent_dir, _) =
        resolve_store_for_run(&args.run_id, args.store.as_deref(), None)?;
    let outcome = execute_fork_with_backend(args, backend, &store, &parent, parent_dir, from_step)?;
    finish_fork(&outcome, args.store.as_deref(), args.json)
}

fn finish_fork(outcome: &ForkOutcome, store_arg: Option<&Path>, json_mode: bool) -> Result<i32> {
    let rec = &outcome.run;
    let sflag = store_flag(store_arg);
    let to = outcome.from_step.saturating_add(20);
    let next = vec![
        format!("rewind where {}{sflag}", rec.run_id),
        format!(
            "rewind events {} --from {} --to {to}{sflag}",
            rec.run_id, outcome.from_step
        ),
        format!("rewind replay {}{sflag}", rec.run_id),
    ];

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if json_mode {
        let mut val = serde_json::to_value(rec)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(outcome.store_dir.to_string_lossy().into_owned()),
            );
        }
        let val = attach_next_json(val, next);
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        if write_line_ignoring_broken_pipe(
            &mut out,
            format_args!(
                "fork {} from {}@{}: status={} seed={} steps={} events={}",
                rec.run_id,
                outcome.parent_run_id,
                outcome.from_step,
                rec.status,
                rec.seed,
                rec.steps,
                rec.event_count
            ),
        )? {
            if let Some(failure) = &rec.failure {
                let _ = write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!("failure [{}]: {}", failure.kind, failure.message),
                )?;
            }
            print_next_pointers(&mut out, &next)?;
        }
    }
    flush_ignoring_broken_pipe(&mut out)?;

    Ok(match rec.status {
        RunStatus::Pass => 0,
        RunStatus::Divergence => 2,
        _ => 1,
    })
}

pub fn handle_fork_sweep_unified(args: &UnifiedForkSweepArgs) -> Result<i32> {
    let (store, parent, parent_dir, _) =
        resolve_store_for_run(&args.sweep.run_id, args.sweep.store.as_deref(), None)?;
    let runtime = match args.runtime {
        RuntimeChoice::Auto => parent.runtime,
        RuntimeChoice::Jvm => RuntimeKind::Jvm,
        RuntimeChoice::Python => RuntimeKind::Python,
    };

    let outcome = match runtime {
        RuntimeKind::Jvm => {
            let backend = JvmBackend {
                extra: args.jvm.clone(),
            };
            execute_fork_sweep_with_backend(&args.sweep, &backend, &store, &parent, parent_dir)?
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: args.python.clone(),
            };
            execute_fork_sweep_with_backend(&args.sweep, &backend, &store, &parent, parent_dir)?
        }
    };

    finish_fork_sweep(&outcome, args.sweep.store.as_deref(), args.sweep.json)
}

pub fn handle_fork_sweep_with_backend(
    args: &ForkSweepArgs,
    backend: &dyn CliBackend,
) -> Result<i32> {
    let (store, parent, parent_dir, _) =
        resolve_store_for_run(&args.run_id, args.store.as_deref(), None)?;
    let outcome = execute_fork_sweep_with_backend(args, backend, &store, &parent, parent_dir)?;
    finish_fork_sweep(&outcome, args.store.as_deref(), args.json)
}

fn finish_fork_sweep(
    outcome: &ForkSweepOutcome,
    store_arg: Option<&Path>,
    json_mode: bool,
) -> Result<i32> {
    let res = &outcome.result;
    let sflag = store_flag(store_arg);
    let next = if let Some(fail_rec) = &res.first_failure {
        let step = fail_rec
            .failure
            .as_ref()
            .and_then(|f| f.step.or_else(|| f.divergence.as_ref().map(|d| d.step)))
            .or(fail_rec.fork_from_step)
            .unwrap_or(fail_rec.steps);
        let from = step.saturating_sub(10);
        let to = step.saturating_add(10);
        vec![
            format!("rewind where {} --step {step}{sflag}", fail_rec.run_id),
            format!("rewind replay {}{sflag}", fail_rec.run_id),
            format!(
                "rewind events {} --from {from} --to {to}{sflag}",
                fail_rec.run_id
            ),
        ]
    } else {
        vec![
            format!("rewind where {}{sflag}", res.parent_run_id),
            format!("rewind ls{sflag}"),
        ]
    };

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if json_mode {
        let mut val = serde_json::to_value(res)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(outcome.store_dir.to_string_lossy().into_owned()),
            );
        }
        let val = attach_next_json(val, next);
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        let first_suffix = res
            .first_failure
            .as_ref()
            .map(|f| {
                format!(
                    " (first failure: run {} at step {} seed={})",
                    f.run_id,
                    f.fork_from_step.unwrap_or(0),
                    f.seed
                )
            })
            .unwrap_or_default();
        let mut keep = write_line_ignoring_broken_pipe(
            &mut out,
            format_args!(
                "fork-sweep {} [{}..={} stride={}]: {} executed, {} passed, {} failed{}",
                res.parent_run_id,
                res.from_step,
                res.to_step,
                res.stride,
                res.total_executed,
                res.passed,
                res.failed_runs.len(),
                first_suffix
            ),
        )?;
        if keep {
            if let Some(first) = &res.first_failure {
                if let Some(failure) = &first.failure {
                    keep = write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!("failure [{}]: {}", failure.kind, failure.message),
                    )?;
                }
            }
        }
        if keep && res.failed_runs.len() > 1 {
            keep = write_line_ignoring_broken_pipe(
                &mut out,
                format_args!("failing runs ({}):", res.failed_runs.len()),
            )?;
            for fail in res.failed_runs.iter().take(10) {
                if !keep {
                    break;
                }
                keep = write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!(
                        "  {} step={} seed={} status={}",
                        fail.run_id,
                        fail.fork_from_step.unwrap_or(0),
                        fail.seed,
                        fail.status
                    ),
                )?;
            }
        }
        if keep {
            print_next_pointers(&mut out, &next)?;
        }
    }
    flush_ignoring_broken_pipe(&mut out)?;

    Ok(if res.failed_runs.is_empty() { 0 } else { 1 })
}

pub fn handle_check_build(args: &CheckBuildArgs) -> Result<i32> {
    let report = run_gradle_check_build(&GradleCheckBuildParams {
        project_dir: args.dir.to_string_lossy().into_owned(),
        tasks: args.tasks.clone(),
        seeds: args.seeds,
        base_seed: args.base_seed,
        gradle_args: args.gradle_args.clone(),
        output_files: args.output_files.clone(),
        stop_on_conflict: Some(args.stop_on_conflict),
        pairwise: args.pairwise,
        parallel_clones: args.parallel_clones,
        jobs: args.jobs,
    })?;

    let dir_arg = if args.dir == Path::new(".") {
        String::new()
    } else {
        format!(" --dir {}", shell_quote_arg(&args.dir.to_string_lossy()))
    };
    let task_list: Vec<String> = args.tasks.iter().map(|t| shell_quote_arg(t)).collect();
    let has_issue = report.failed > 0 || report.output_variants > 1;
    let next = if has_issue {
        vec![
            format!("rewind diagnose{dir_arg}"),
            format!(
                "rewind check-build{dir_arg} --seeds 20 -- {}",
                task_list.join(" ")
            ),
        ]
    } else {
        vec!["rewind ls".to_string()]
    };

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if args.json {
        let val = attach_next_json(serde_json::to_value(&report)?, next);
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!(
                "check-build: {}/{} seeds passed, {} failed, {} unique task orders, {} output variants ({} ms)",
                report.passed,
                report.total_seeds,
                report.failed,
                report.unique_task_orders,
                report.output_variants,
                report.total_duration_ms
            ),
        )?;
        if !report.conflicting_task_pairs.is_empty() {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!(
                    "conflicting task pairs ({}):",
                    report.conflicting_task_pairs.len()
                ),
            )?;
            for pair in &report.conflicting_task_pairs {
                write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!(
                        "  {} -> {} (passed {}x, failed {}x when reversed)",
                        pair.earlier_in_pass, pair.later_in_pass, pair.pass_count, pair.fail_count
                    ),
                )?;
            }
        }
        write_line_ignoring_broken_pipe(&mut out, format_args!("diagnosis: {}", report.diagnosis))?;
        print_next_pointers(&mut out, &next)?;
    }
    flush_ignoring_broken_pipe(&mut out)?;

    Ok(if has_issue { 1 } else { 0 })
}

pub fn handle_ls_unified(args: &LsArgs) -> Result<i32> {
    let status_filter = match &args.status {
        Some(s) => match RunStatus::from_str_name(s) {
            Some(parsed) => Some(parsed),
            None => bail!("unknown status '{s}'"),
        },
        None => None,
    };

    let res = list_runs_across_stores(
        args.store.as_deref(),
        None,
        status_filter,
        args.target.as_deref(),
        args.limit,
    )?;

    let sflag = store_flag(args.store.as_deref());
    let next = build_ls_next_pointers(&res.runs, &sflag);

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if args.json {
        let searched: Vec<String> = res
            .searched_stores
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let val = json!({
            "storeDir": res.primary_store_dir.to_string_lossy(),
            "searchedStores": searched,
            "count": res.runs.len(),
            "runs": res.runs,
            "next": next,
        });
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else if res.runs.is_empty() {
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!(
                "no runs in {} (checked .rewind-rt/runs, .rewind/runs, build/reports/rewind/runs)",
                res.primary_store_dir.display()
            ),
        )?;
        print_next_pointers(&mut out, &next)?;
    } else {
        if write_line_ignoring_broken_pipe(
            &mut out,
            format_args!(
                "{:<12} {:<15} {:<7} {:<8} {:<10} {:<8} {}",
                "RUN_ID", "STATUS", "RUNTIME", "STRAT", "SEED", "STEPS", "TARGET"
            ),
        )? {
            for r in &res.runs {
                if !write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!(
                        "{:<12} {:<15} {:<7} {:<8} {:<10} {:<8} {}",
                        r.run_id,
                        r.status.to_string(),
                        r.runtime.to_string(),
                        r.strategy.to_string(),
                        r.seed,
                        r.steps,
                        r.target
                    ),
                )? {
                    break;
                }
            }
            print_next_pointers(&mut out, &next)?;
        }
    }

    flush_ignoring_broken_pipe(&mut out)?;
    Ok(0)
}

fn build_ls_next_pointers(runs: &[RunRecord], sflag: &str) -> Vec<String> {
    if let Some(target_run) = runs.iter().find(|r| !r.status.is_pass()).or_else(|| runs.first()) {
        let step_flag = target_run
            .failure
            .as_ref()
            .and_then(|f| f.step.or_else(|| f.divergence.as_ref().map(|d| d.step)))
            .map(|s| format!(" --step {s}"))
            .unwrap_or_default();
        vec![
            format!("rewind where {}{step_flag}{sflag}", target_run.run_id),
            format!("rewind replay {}{sflag}", target_run.run_id),
        ]
    } else {
        vec![
            "rewind diagnose".to_string(),
            "rewind check -- <target>".to_string(),
        ]
    }
}

pub fn handle_jvm_namespace(ns: &JvmNamespaceArgs) -> Result<i32> {
    let backend = JvmBackend {
        extra: ns.extra.clone(),
    };
    match &ns.command {
        RuntimeSubcommand::Check(args) => run_check_and_print(args, &backend, RuntimeKind::Jvm),
        RuntimeSubcommand::Replay(args) => handle_replay_with_backend(args, &backend),
        RuntimeSubcommand::Fork(args) => handle_fork_with_backend(args, &backend),
        RuntimeSubcommand::ForkSweep(args) => handle_fork_sweep_with_backend(args, &backend),
        RuntimeSubcommand::Where(args) => handle_where(args),
        RuntimeSubcommand::Events(args) => handle_events_unified(args),
        RuntimeSubcommand::Ls(args) => handle_ls_unified(args),
    }
}

pub fn handle_py_namespace(ns: &PyNamespaceArgs) -> Result<i32> {
    let backend = PythonBackend {
        extra: ns.extra.clone(),
    };
    match &ns.command {
        RuntimeSubcommand::Check(args) => run_check_and_print(args, &backend, RuntimeKind::Python),
        RuntimeSubcommand::Replay(args) => handle_replay_with_backend(args, &backend),
        RuntimeSubcommand::Fork(args) => handle_fork_with_backend(args, &backend),
        RuntimeSubcommand::ForkSweep(args) => handle_fork_sweep_with_backend(args, &backend),
        RuntimeSubcommand::Where(args) => handle_where(args),
        RuntimeSubcommand::Events(args) => handle_events_unified(args),
        RuntimeSubcommand::Ls(args) => handle_ls_unified(args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn infer_check_runtime_detects_python_and_jvm() {
        let empty_dir = tempdir().unwrap();
        let jvm = JvmCliExtra::default();
        let py = PythonCliExtra::default();

        assert_eq!(
            infer_check_runtime(
                RuntimeChoice::Auto,
                &["tests/test_counter.py::test_buggy".to_string()],
                &jvm,
                &py,
                empty_dir.path()
            ),
            RuntimeKind::Python
        );
        assert_eq!(
            infer_check_runtime(
                RuntimeChoice::Auto,
                &["script.py".to_string()],
                &jvm,
                &py,
                empty_dir.path()
            ),
            RuntimeKind::Python
        );
        assert_eq!(
            infer_check_runtime(
                RuntimeChoice::Auto,
                &["com.example.CounterTest#counterBuggy".to_string()],
                &jvm,
                &py,
                empty_dir.path()
            ),
            RuntimeKind::Jvm
        );
        assert_eq!(
            infer_check_runtime(
                RuntimeChoice::Auto,
                &["CustomTarget".to_string()],
                &jvm,
                &py,
                empty_dir.path()
            ),
            RuntimeKind::Jvm
        );

        let py_dir = tempdir().unwrap();
        std::fs::write(py_dir.path().join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        assert_eq!(
            infer_check_runtime(
                RuntimeChoice::Auto,
                &["CustomTarget".to_string()],
                &jvm,
                &py,
                py_dir.path()
            ),
            RuntimeKind::Python
        );
        // `#` still forces JVM even when pyproject.toml exists
        assert_eq!(
            infer_check_runtime(
                RuntimeChoice::Auto,
                &["com.example.CounterTest#counterBuggy".to_string()],
                &jvm,
                &py,
                py_dir.path()
            ),
            RuntimeKind::Jvm
        );
        // Default PythonCliExtra (SharedOp) must NOT force Python on a plain JVM target
        assert_eq!(
            infer_check_runtime(
                RuntimeChoice::Auto,
                &["CounterTest".to_string()],
                &jvm,
                &PythonCliExtra::default(),
                empty_dir.path()
            ),
            RuntimeKind::Jvm
        );
        // Explicit `--preempt-on line` still infers Python
        let py_line = PythonCliExtra {
            preempt_on: rewindpy_cli::project::PreemptOn::Line,
            ..PythonCliExtra::default()
        };
        assert_eq!(
            infer_check_runtime(
                RuntimeChoice::Auto,
                &["CustomTarget".to_string()],
                &jvm,
                &py_line,
                empty_dir.path()
            ),
            RuntimeKind::Python
        );
    }

    #[test]
    fn check_build_args_parses_pairwise_parallel_clones_and_jobs() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: CheckBuildArgs,
        }

        let parsed = Wrap::try_parse_from([
            "check-build",
            "--pairwise",
            "--parallel-clones",
            "--jobs",
            "4",
            "--",
            ":a:taskA",
            ":b:taskB",
        ])
        .unwrap();
        assert!(parsed.args.pairwise);
        assert!(parsed.args.parallel_clones);
        assert_eq!(parsed.args.jobs, Some(4));
        assert_eq!(
            parsed.args.tasks,
            vec![":a:taskA".to_string(), ":b:taskB".to_string()]
        );

        let defaults = Wrap::try_parse_from(["check-build"]).unwrap();
        assert!(!defaults.args.pairwise);
        assert!(!defaults.args.parallel_clones);
        assert_eq!(defaults.args.jobs, None);
    }

    #[test]
    fn unified_check_args_parses_wave4_flags_and_strategies() {
        use clap::Parser;
        use rewind_cli_common::cli::CliStrategy;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: UnifiedCheckArgs,
        }

        let parsed = Wrap::try_parse_from([
            "check",
            "--collection-shuffle",
            "--check-static-mutation",
            "--detect-port-leaks",
            "--detect-check-then-act",
            "--detect-fragile-asserts",
            "--shuffle-classpath",
            "--no-cache",
            "--strategy",
            "exhaustive",
            "--all-deterministic",
            "--",
            "tests/test_ex.py::test_a",
        ])
        .unwrap();

        assert!(parsed.args.check.perturbations.collection_shuffle);
        assert!(parsed.args.check.perturbations.check_static_mutation);
        assert!(parsed.args.check.perturbations.detect_port_leaks);
        assert!(parsed.args.check.perturbations.detect_check_then_act);
        assert!(parsed.args.check.perturbations.detect_fragile_asserts);
        assert!(parsed.args.check.perturbations.shuffle_classpath);
        assert!(parsed.args.check.no_cache);
        assert_eq!(parsed.args.check.strategy, CliStrategy::Exhaustive);
        assert!(parsed.args.check.all_deterministic);

        let guided = Wrap::try_parse_from([
            "check",
            "--strategy",
            "guided",
            "--",
            "tests/test_ex.py::test_a",
        ])
        .unwrap();
        assert_eq!(guided.args.check.strategy, CliStrategy::Guided);
    }

    #[test]
    fn diagnose_args_parses_log_flag() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: DiagnoseArgs,
        }

        let parsed = Wrap::try_parse_from([
            "diagnose",
            "--dir",
            "demo",
            "--log",
            "build.log",
            "--json",
        ])
        .unwrap();
        assert_eq!(parsed.args.dir, PathBuf::from("demo"));
        assert_eq!(parsed.args.log, Some(PathBuf::from("build.log")));
        assert!(parsed.args.json);
    }

    #[test]
    fn unified_check_output_formats_exhaustive_guided_clustering_and_next() {
        use rewind_core::cluster::{ClusterReport, FailureCluster, OrderingPredicateScore};
        use rewind_core::exhaustive::ExhaustiveReport;
        use rewind_core::guided::GuidedReport;
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::{
            FailureInfo, PerturbationConfig, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
            DEFAULT_VIRTUAL_CPUS,
        };

        let fail_rec = RunRecord {
            format_version: 1,
            run_id: "fail1234".to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12".to_string(),
            target: "test.py::test_race".to_string(),
            command: vec!["python".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Exhaustive,
            seed: 0,
            depth: 2,
            max_steps: 1000,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps: 12,
            virtual_time_ns: 0,
            event_count: 4,
            event_hash: "sha256:11".to_string(),
            failure: Some(FailureInfo {
                kind: "assertion_error".to_string(),
                message: "boom".to_string(),
                step: Some(8),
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
            perturbations: PerturbationConfig::default(),
        };

        let outcome = CheckOutcome {
            batch: CheckBatchResult {
                records: vec![fail_rec.clone()],
                retained_passing: Vec::new(),
                failed_runs: vec![fail_rec],
            },
            distinct_schedules: 1,
            analysis: None,
            exhaustive: Some(ExhaustiveReport {
                max_preemptions: 1,
                explored: 5,
                pruned_equivalent: 2,
                pruned_preemption_bound: 3,
                exhaustive_proven: false,
                budget_exhausted: false,
                passed: 0,
                failed: 1,
                records: Vec::new(),
                retained_passing: Vec::new(),
                failed_runs: Vec::new(),
            }),
            guided: Some(GuidedReport {
                total_schedules: 4,
                passed: 3,
                failed: 1,
                unique_edges: 7,
                read_from_edges: 3,
                lock_order_edges: 2,
                sync_handoff_edges: 2,
                corpus_size: 4,
                records: Vec::new(),
                retained_passing: Vec::new(),
                failed_runs: Vec::new(),
            }),
            clustering: Some(ClusterReport {
                summary: "1 distinct bugs across 1 failing seeds".to_string(),
                total_runs: 1,
                passing_runs: 0,
                failing_runs: 1,
                distinct_bugs: 1,
                clusters: vec![FailureCluster {
                    cluster_id: "cluster-1".to_string(),
                    exception_type: "AssertionError".to_string(),
                    normalized_top_frames: vec!["test.py".to_string()],
                    deciding_step_loc: "test.py:8".to_string(),
                    count: 1,
                    run_ids: vec!["fail1234".to_string()],
                    sample_message: "boom".to_string(),
                }],
                ordering_predicates: vec![OrderingPredicateScore {
                    site_a: "test.py:4".to_string(),
                    site_b: "test.py:9".to_string(),
                    predicate: "test.py:4 before test.py:9".to_string(),
                    score: 1.0,
                    p_fail_given_a_before_b: 1.0,
                    p_fail_given_b_before_a: 0.0,
                    a_before_b_pass: 0,
                    a_before_b_fail: 1,
                    b_before_a_pass: 1,
                    b_before_a_fail: 0,
                    support: 2,
                }],
            }),
            target: "test.py::test_race".to_string(),
        };

        let next = build_check_next_pointers(&outcome, None);
        assert!(next.iter().any(|p| p == "rewind confirm fail1234"));
        assert!(next.iter().any(|p| p == "rewind cluster"));

        let mut txt_buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Python, &next, false, &mut txt_buf)
            .unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(txt.contains("exhaustive: max_preemptions=1 explored=5 pruned_equivalent=2 pruned_preemption_bound=3 exhaustive_proven=false"));
        assert!(txt.contains("guided: unique_edges=7"));
        assert!(txt.contains("corpus_size=4"));
        assert!(txt.contains("clustering: 1 distinct bugs across 1 failing seeds"));
        assert!(txt.contains("test.py:4 before test.py:9 (score=1.000"));
        assert!(txt.contains("next: rewind confirm fail1234"));
        assert!(txt.contains("next: rewind cluster"));

        let mut json_buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Python, &next, true, &mut json_buf)
            .unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["distinctSchedules"], 1);
        assert_eq!(val["exhaustive"]["maxPreemptions"], 1);
        assert_eq!(val["guided"]["uniqueEdges"], 7);
        assert_eq!(val["clustering"]["distinctBugs"], 1);
        assert!(txt.contains("1 schedules (1 distinct, python): 0 passed, 1 failed"));
    }
}
