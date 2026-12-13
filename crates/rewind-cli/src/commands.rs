use crate::pointers::{attach_next_json, print_next_pointers, shell_quote_arg, store_flag};
use anyhow::{bail, Result};
use clap::{Args, Subcommand, ValueEnum};
use rewind_cli_common::cli::{
    CheckArgs, EventsArgs, ForkArgs, ForkSweepArgs, LsArgs, ReplayArgs, SnapshotCliArgs,
};
use rewind_cli_common::commands::{
    apply_events_limit, compact_exhaustive_json, compact_run_record_json, compact_run_slice_json,
    execute_check_with_backend_for_signature, execute_fork_sweep_with_backend,
    execute_fork_with_backend, execute_replay_with_backend, flush_ignoring_broken_pipe,
    write_line_ignoring_broken_pipe, CheckOutcome, CliBackend, ForkOutcome, ForkSweepOutcome,
    ReplayOutcome, CHECK_JSON_MAX_RUNS,
};
use rewind_core::cluster::cluster_runs;
use rewind_core::events::format_event_summary;
use rewind_core::gradle::{
    run_gradle_check_build_with_options, run_gradle_diagnose_with_log, CheckBuildOptions,
    CheckBuildStatus, GradleCheckBuildParams, GradleDiagnoseParams,
};
use rewind_core::log_signatures::SignatureCategory;
use rewind_core::prerequisites::{
    detect_missing_prerequisites, MissingPrerequisite, PrerequisiteKind,
};
use rewind_core::schema::{
    classify_outcome, tag_perturbation_and_signature, CanonicalEvent, EventKind,
    ExpectedSignature, FaultTelemetry, OutcomeBreakdown, OutcomeClass, RunRecord, RunStatus,
    RuntimeKind,
};
use rewind_core::store::{list_runs_across_stores, resolve_store_dir, resolve_store_for_run, RunStore};
use rewind_core::where_state::{reconstruct_where_from_store, WhereSnapshot};
use rewind_core::why_no_repro::inspect_why_no_repro_with;
use rewindjvm_cli::{CliJdkVendor, JvmBackend, JvmCliExtra};
use rewindpy_cli::{PythonBackend, PythonCliExtra};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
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

    /// Optional Gradle build/console log file. Gradle's failure block (`* Where:`, `* What went
    /// wrong:`) supplies the root cause and script location, and configuration-time failures
    /// (which never produce `failure-report.json`) are reported from it; `[infra]` vs `[code]`
    /// signatures are also classified.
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

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,

    /// Expected failure signature expression(s) (`stack:...`, `assert:...`, `exception:...`, `rpc_status:...`, `rpc_method:...`).
    #[arg(long = "expected-signature", value_name = "EXPR")]
    pub expected_signature: Vec<String>,

    /// Path to an expected failure signature file (JSON or line-separated expressions).
    #[arg(long = "signature-file", value_name = "PATH")]
    pub signature_file: Option<PathBuf>,
}

/// Load and merge an optional [`ExpectedSignature`] from inline CLI expressions and a signature file.
pub(crate) fn load_expected_signature(
    exprs: &[String],
    signature_file: Option<&Path>,
) -> Result<Option<ExpectedSignature>> {
    let mut sig = ExpectedSignature::from_exprs(exprs);
    if let Some(path) = signature_file {
        sig.merge(ExpectedSignature::from_file(path)?);
    }
    Ok(if sig.is_empty() { None } else { Some(sig) })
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
pub struct WhyNoReproArgs {
    /// Optional run ID or unique prefix (>= 4 chars) to inspect.
    pub run_id: Option<String>,

    /// Optional capsule JSON file from an original failing or CI environment to compare against.
    #[arg(long, value_name = "PATH")]
    pub capsule: Option<PathBuf>,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Filter recorded batch runs by target name (substring) when no `run_id` is supplied. One
    /// target is reported per call: an exact match wins; if the substring matches several
    /// targets, the target of the newest matching run is reported and the others are listed
    /// (`runScope.matchedTargets`) so you can pass the full name instead.
    #[arg(long, value_name = "TARGET")]
    pub target: Option<String>,

    /// Consider every stored run of the target. By default only the newest coherent batch is
    /// inspected: runs sharing the newest run's inputsHash (or, if that leaves fewer than 2 runs,
    /// runs started at most 10 minutes before the newest); older runs are counted in
    /// `runScope.ignoredOlderRuns`.
    #[arg(long)]
    pub all_runs: bool,

    /// Emit machine-readable JSON (`WhyNoReproReport`) including `"next"` pointers.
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

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,
}

#[derive(Clone, Debug, Args)]
pub struct UnifiedForkArgs {
    /// Override runtime (`auto` infers from parent `run.json`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    #[command(flatten)]
    pub fork: ForkArgs,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,
}

#[derive(Clone, Debug, Args)]
pub struct UnifiedForkSweepArgs {
    /// Override runtime (`auto` infers from parent `run.json`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    #[command(flatten)]
    pub sweep: ForkSweepArgs,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,
}

#[derive(Clone, Debug, Args)]
pub struct CheckBuildArgs {
    /// Gradle project root containing `./gradlew` (defaults to `.`).
    #[arg(long, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Number of task-order seeds to execute (must be >= 1).
    #[arg(long, default_value_t = 10, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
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

    /// Prioritize task pairs with detected file/I/O overlaps from hermeticity / BuildFS reports.
    #[arg(long)]
    pub targeted: bool,

    /// Rewind init script (`rewind-init.gradle.kts`) to inject with `-I` so the build records
    /// task order without applying `dev.rewind.jvm`. Default: skipped when the build applies the
    /// plugin; otherwise `REWIND_GRADLE_INIT_SCRIPT`, `$REWIND_HOME/gradle/`, `~/.rewind/gradle/`,
    /// next to this binary, or the copy embedded in this binary (extracted to the rewind cache).
    #[arg(long, value_name = "PATH", conflicts_with = "no_init_script")]
    pub init_script: Option<PathBuf>,

    /// Never inject the rewind init script; rely on the build applying `dev.rewind.jvm` itself
    /// (the run is reported `not_verified`, exit 2, when no task order is recorded).
    #[arg(long)]
    pub no_init_script: bool,

    /// Keep outputs left by earlier seeds. By default every seed passes
    /// `-Prewind.cleanStaleOutputs=true` so the plugin deletes the declared outputs of the scheduled
    /// tasks first, and a missing task dependency cannot pass on a previous seed's leftovers.
    #[arg(long)]
    pub keep_stale_outputs: bool,

    /// Execute seeds concurrently in isolated copy-on-write workspace clones when `--jobs > 1`.
    #[arg(long)]
    pub parallel_clones: bool,

    /// Parallel worker job count when `--parallel-clones` is enabled.
    #[arg(long, value_name = "N")]
    pub jobs: Option<usize>,

    /// Keypoint snapshot acceleration options.
    #[command(flatten, next_help_heading = "Snapshot Options")]
    pub snapshot: SnapshotCliArgs,

    /// Drop non-loopback network in VM/netns after dependency warmup.
    #[arg(long, help_heading = "Toolchain & Output Options")]
    pub vm_offline: bool,

    /// Hermetic GPLv2+CE JDK vendor cached via `rewind jdk-fetch`.
    #[arg(long, value_enum, value_name = "VENDOR", help_heading = "Toolchain & Output Options")]
    pub jdk_vendor: Option<CliJdkVendor>,

    /// Hermetic JDK major version (`8`, `11`, `17`, `19`, `21`, `25`) cached via `rewind jdk-fetch`.
    #[arg(long, value_name = "VER", help_heading = "Toolchain & Output Options")]
    pub jdk_version: Option<u16>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long, help_heading = "Toolchain & Output Options")]
    pub json: bool,

    /// Gradle task(s) to execute (e.g. `check` or `:sub-a:gen :sub-b:use`).
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TASKS",
        help_heading = "Arguments"
    )]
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
    #[command(after_help = "See Also:\n  rewind check --help   Full unified command documentation, flags, and examples")]
    Check(CheckArgs),
    /// Replay a recorded run and verify exact eventHash parity.
    #[command(after_help = "See Also:\n  rewind replay --help   Full unified command documentation, flags, and examples")]
    Replay(ReplayArgs),
    /// Replay through a step, then explore a new schedule from there.
    #[command(after_help = "See Also:\n  rewind fork --help   Full unified command documentation, flags, and examples")]
    Fork(ForkArgs),
    /// Sweep fork steps across `[from, to]` to surface suffix failures.
    #[command(after_help = "See Also:\n  rewind fork-sweep --help   Full unified command documentation, flags, and examples")]
    ForkSweep(ForkSweepArgs),
    /// Reconstruct thread/lock/blocked/sleeping state at a step.
    #[command(after_help = "See Also:\n  rewind where --help   Full unified command documentation, flags, and examples")]
    Where(WhereArgs),
    /// Inspect canonical events recorded for a run.
    #[command(after_help = "See Also:\n  rewind events --help   Full unified command documentation, flags, and examples")]
    Events(EventsArgs),
    /// List recorded runs across Rewind stores.
    #[command(after_help = "See Also:\n  rewind ls --help   Full unified command documentation, flags, and examples")]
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

    if jvm.cp.is_some()
        || jvm.junit
        || jvm.agent_jar.is_some()
        || !jvm.jvm_args.is_empty()
        || jvm.gradle_task.is_some()
    {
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

    let cd_prefix = if args.dir == Path::new(".") {
        String::new()
    } else {
        format!("cd {} && ", shell_quote_arg(&args.dir.to_string_lossy()))
    };

    let log_arg = args
        .log
        .as_ref()
        .map(|l| format!(" --log {}", shell_quote_arg(&l.to_string_lossy())))
        .unwrap_or_default();
    for action in &report.next_actions {
        if action.tool == "rewind_check" {
            // Complete command: run from the project with the Test task resolving the classpath.
            let Some(target) = action.args.get("target").and_then(|v| v.as_str()) else {
                continue;
            };
            let gradle_task = action
                .args
                .get("gradle_task")
                .and_then(|v| v.as_str())
                .map(|t| format!(" --gradle-task {}", shell_quote_arg(t)))
                .unwrap_or_default();
            let port = if action.args.get("detect_port_leaks").and_then(|v| v.as_bool()) == Some(true) {
                " --detect-port-leaks"
            } else {
                ""
            };
            let cmd = format!(
                "{cd_prefix}rewind check --runtime jvm --junit{gradle_task}{port} --seeds 50 -- {}",
                shell_quote_arg(target)
            );
            if !next.contains(&cmd) {
                next.push(cmd);
            }
        } else if action.tool == "inspect_worker_crash" {
            if let Some(task) = action.args.get("task").and_then(|v| v.as_str()) {
                next.push(format!("{cd_prefix}./gradlew {} --info", shell_quote_arg(task)));
            }
        } else if action.tool == "rewind_why_failed" && action.args.get("signature_id").is_none() {
            let cmd = format!("rewind why-failed --dir {}{log_arg}", shell_quote_arg(&args.dir.to_string_lossy()));
            if !next.contains(&cmd) {
                next.push(cmd);
            }
        } else if action.tool == "check_dependency" {
            let coordinate = action.args.get("coordinate").and_then(|v| v.as_str());
            if let Some(coord) = coordinate {
                let ga: String = coord.split(':').take(2).collect::<Vec<_>>().join(":");
                let (proj, conf) = match action.args.get("configuration").and_then(|v| v.as_str()) {
                    Some(c) => match c.rsplit_once(':') {
                        Some((p, name)) if p.is_empty() => (":".to_string(), name.to_string()),
                        Some((p, name)) => (format!("{p}:"), name.to_string()),
                        None => (":".to_string(), c.to_string()),
                    },
                    None => (":".to_string(), "compileClasspath".to_string()),
                };
                let cd = if args.dir == Path::new(".") {
                    String::new()
                } else {
                    format!("cd {} && ", shell_quote_arg(&args.dir.to_string_lossy()))
                };
                next.push(format!(
                    "{cd}./gradlew {}dependencyInsight --configuration {} --dependency {}",
                    if proj == ":" { String::new() } else { proj },
                    shell_quote_arg(&conf),
                    shell_quote_arg(&ga)
                ));
            }
        } else if action.tool == "fix_compile_error" {
            if let Some(task) = action.args.get("task").and_then(|v| v.as_str()) {
                let cd = if args.dir == Path::new(".") {
                    String::new()
                } else {
                    format!("cd {} && ", shell_quote_arg(&args.dir.to_string_lossy()))
                };
                next.push(format!("{cd}./gradlew {}", shell_quote_arg(task)));
            }
        } else if action.tool == "fix_build_script" {
            // Configuration-time failure: name the script line to edit, then the cheapest
            // re-run that evaluates every build script again.
            if let Some(w) = action.args.get("where").filter(|w| !w.is_null()) {
                if let Some(file) = w.get("file").and_then(|v| v.as_str()) {
                    let loc = match w.get("line").and_then(|v| v.as_u64()) {
                        Some(l) => format!("{file}:{l}"),
                        None => file.to_string(),
                    };
                    next.push(format!("edit {}", shell_quote_arg(&loc)));
                }
            }
            let cd = if args.dir == Path::new(".") {
                String::new()
            } else {
                format!("cd {} && ", shell_quote_arg(&args.dir.to_string_lossy()))
            };
            let cmd = format!("{cd}./gradlew help --stacktrace");
            if !next.contains(&cmd) {
                next.push(cmd);
            }
        } else if action.tool == "rewind_gradle_check_build" {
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
            // The port-leak check for a failing test is already listed as a complete command.
            let already_listed = cmd.contains("--detect-port-leaks")
                && cmd.rsplit_once(" -- ").is_some_and(|(_, target)| {
                    next.iter().any(|n| {
                        n.contains("--detect-port-leaks")
                            && n.rsplit_once(" -- ").is_some_and(|(_, t)| {
                                t.trim_matches('\'') == target.trim_matches('\'')
                            })
                    })
                });
            if !already_listed && !next.contains(cmd) {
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
        for e in &report.evidence {
            write_line_ignoring_broken_pipe(&mut out, format_args!("evidence: {e}"))?;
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
                if let Some(kind) = &task.root_cause_kind {
                    write_line_ignoring_broken_pipe(&mut out, format_args!("    cause kind: {kind}"))?;
                }
                if let Some(w) = &task.where_location {
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!("    where: {} {}", w.kind, w.display()),
                    )?;
                }
                if let Some(wrapper) = &task.wrapper_message {
                    write_line_ignoring_broken_pipe(&mut out, format_args!("    gradle: {wrapper}"))?;
                }
                for ce in &task.compiler_errors {
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!("    compiler error: {}", ce.display()),
                    )?;
                }
                if let Some(we) = &task.worker_exit {
                    let mut parts = vec![we.process.clone()];
                    parts.extend(we.signal.as_ref().map(|s| format!("signal={s}")));
                    parts.extend(we.exit_code.map(|c| format!("exit={c}")));
                    parts.extend(we.duration_ms.map(|d| format!("duration={} s", d / 1000)));
                    parts.extend(we.crash_kind.as_ref().map(|k| format!("crashKind={k}")));
                    if !we.jvm_args.is_empty() {
                        parts.push(format!("jvm args: {}", we.jvm_args.join(" ")));
                    }
                    parts.extend(we.test_report.as_ref().map(|r| format!("test report: {r}")));
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!("    worker exit: {}", parts.join("; ")),
                    )?;
                }
            }
        }
        let config_failures: Vec<_> = report
            .log_failures
            .iter()
            .filter(|f| f.task_path.is_none())
            .collect();
        if !config_failures.is_empty() {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!("configuration failures ({}):", config_failures.len()),
            )?;
            for f in config_failures {
                let cause = f
                    .root_cause
                    .as_deref()
                    .or(f.what_went_wrong.first().map(String::as_str))
                    .unwrap_or("");
                write_line_ignoring_broken_pipe(&mut out, format_args!("  - {cause}"))?;
                write_line_ignoring_broken_pipe(&mut out, format_args!("    cause kind: {}", f.kind))?;
                if let Some(w) = &f.where_location {
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!("    where: {} {}", w.kind, w.display()),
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
            && report.log_failures.is_empty()
            && report.status == "no_failures_found"
        {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!("no failing tasks or tests found in {}", report.project_dir),
            )?;
        }
        // Why the first pointer is first (port collisions, dead workers, compiler errors, ...).
        if let Some(first) = report.next_actions.first() {
            write_line_ignoring_broken_pipe(&mut out, format_args!("why: {}", first.reason))?;
        }
        print_next_pointers(&mut out, &next)?;
    }
    flush_ignoring_broken_pipe(&mut out)?;
    Ok(0)
}

pub fn handle_check_unified(args: &UnifiedCheckArgs) -> Result<i32> {
    let expected_sig =
        load_expected_signature(&args.expected_signature, args.signature_file.as_deref())?;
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
            run_check_and_print_with_signature(
                &args.check,
                &backend,
                RuntimeKind::Jvm,
                expected_sig.as_ref(),
            )
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: args.python.clone(),
            };
            run_check_and_print_with_signature(
                &args.check,
                &backend,
                RuntimeKind::Python,
                expected_sig.as_ref(),
            )
        }
    }
}

pub fn run_check_and_print(
    args: &CheckArgs,
    backend: &dyn CliBackend,
    runtime: RuntimeKind,
) -> Result<i32> {
    run_check_and_print_with_signature(args, backend, runtime, None)
}

fn apply_signature_and_refresh_clustering(
    outcome: &mut CheckOutcome,
    store: &RunStore,
    expected_sig: Option<&ExpectedSignature>,
) -> Result<()> {
    for rec in &mut outcome.batch.records {
        tag_perturbation_and_signature(rec, expected_sig, None);
        if expected_sig.is_some() || rec.perturbation_induced == Some(true) {
            let run_dir = store.root().join(&rec.run_id);
            if run_dir.is_dir() {
                store.write_run_record(&run_dir, rec)?;
            }
        }
    }
    for rec in &mut outcome.batch.failed_runs {
        tag_perturbation_and_signature(rec, expected_sig, None);
    }

    if outcome.clustering.is_some() {
        let mut deciding_locs = BTreeMap::new();
        if let Some(an) = &outcome.analysis {
            if let Some(ev) = &an.deciding_event {
                if !ev.loc.is_empty() {
                    deciding_locs.insert(an.failing_run_id.clone(), ev.loc.clone());
                }
            }
        }
        outcome.clustering = Some(cluster_runs(
            store,
            &outcome.batch.records,
            &deciding_locs,
        )?);
    }

    Ok(())
}

fn run_check_and_print_with_signature(
    args: &CheckArgs,
    backend: &dyn CliBackend,
    runtime: RuntimeKind,
    expected_sig: Option<&ExpectedSignature>,
) -> Result<i32> {
    let mut outcome = execute_check_with_backend_for_signature(args, backend, expected_sig)?;
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    apply_signature_and_refresh_clustering(&mut outcome, &store, expected_sig)?;

    let next = build_check_next_pointers(&outcome, args.store.as_deref());

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_unified_check_output_with_signature(
        &outcome,
        runtime,
        &next,
        expected_sig,
        args.json,
        &mut out,
    )?;
    Ok(rewind_cli_common::commands::check_exit_code(
        &outcome.outcome_breakdown,
    ))
}

fn has_order_or_state_leak_signal(rec: &RunRecord) -> bool {
    if rec.perturbations.check_state_leak
        || rec.perturbations.check_static_mutation
        || rec.perturbations.test_order_seed.is_some()
    {
        return true;
    }
    let Some(f) = &rec.failure else {
        return false;
    };
    let kind_lc = f.kind.to_ascii_lowercase();
    if matches!(
        kind_lc.as_str(),
        "state_leak" | "static_mutation" | "order_dependency"
    ) {
        return true;
    }
    let msg_lc = f.message.to_ascii_lowercase();
    [
        "state leak",
        "state_leak",
        "static mutation",
        "static_mutation",
        "order-dependent",
        "order dependent",
        "test-order",
        "polluter",
    ]
    .iter()
    .any(|pat| msg_lc.contains(pat))
}

fn resolve_outcome_target(outcome: &CheckOutcome) -> &str {
    if !outcome.target.trim().is_empty() {
        outcome.target.as_str()
    } else if let Some(rec) = outcome
        .batch
        .failed_runs
        .first()
        .or_else(|| outcome.harness_error_runs.first())
        .or_else(|| outcome.batch.records.first())
    {
        rec.target.as_str()
    } else {
        ""
    }
}

const NO_SIGNATURE_MATCH_NOTE: &str = "no target failure matched the expected signature; \
firstUnmatchedFailure is a different failure, not the expected one (its decidingStep was not analysed)";

/// Failures of a check batch as seen through `--expected-signature`/`--signature-file`.
///
/// Without a signature, `expected` is the first target failure (the historical behaviour). With
/// one (visible as the `signature_matched` tag `apply_signature_and_refresh_clustering` sets on
/// every record), only target failures (`classify_outcome == TargetFailure`) count: `expected` is
/// the first that matches, `other` the first that does not, and harness errors, environment
/// failures and other non-target outcomes are neither matched nor unmatched failures.
struct SignatureFailures<'a> {
    expected: Option<&'a RunRecord>,
    other: Option<&'a RunRecord>,
    matched: usize,
    unmatched: usize,
}

fn signature_failures(outcome: &CheckOutcome) -> SignatureFailures<'_> {
    fn target_failure(r: &&RunRecord) -> bool {
        classify_outcome(r) == OutcomeClass::TargetFailure
    }
    let records = &outcome.batch.records;
    let failed = &outcome.batch.failed_runs;
    let active = records
        .iter()
        .chain(failed.iter())
        .any(|r| r.signature_matched.is_some());
    if !active {
        return SignatureFailures {
            expected: failed.iter().find(target_failure),
            other: None,
            matched: 0,
            unmatched: 0,
        };
    }
    let pick = |want: bool| {
        let hit = |r: &&RunRecord| target_failure(r) && (r.signature_matched == Some(true)) == want;
        failed.iter().find(hit).or_else(|| records.iter().find(hit))
    };
    let count = |tag: bool| {
        records
            .iter()
            .filter(|r| target_failure(r) && r.signature_matched == Some(tag))
            .count()
    };
    SignatureFailures {
        expected: pick(true),
        other: pick(false),
        matched: count(true),
        unmatched: count(false),
    }
}

fn build_check_next_pointers(outcome: &CheckOutcome, store: Option<&Path>) -> Vec<String> {
    let sflag = store_flag(store);
    let target_str = resolve_outcome_target(outcome);
    let quoted_target = shell_quote_arg(target_str);
    let sig_failures = signature_failures(outcome);

    if let (None, Some(other)) = (sig_failures.expected, sig_failures.other) {
        // An expected signature was given and no failure matched it: localizing the other
        // failure would answer a different question, so it is offered last.
        let step = other.failure.as_ref().and_then(|f| f.step).unwrap_or(other.steps);
        let why_cmd = if target_str.is_empty() {
            format!("rewind why-no-repro{sflag}")
        } else {
            format!("rewind why-no-repro --target {quoted_target}{sflag}")
        };
        return vec![
            why_cmd,
            format!("rewind cluster{sflag}"),
            format!("rewind where {} --step {step}{sflag}", other.run_id),
        ];
    }

    if let Some(fail_rec) = sig_failures.expected {
        let matched_analysis = outcome
            .analysis
            .as_ref()
            .filter(|a| a.failing_run_id == fail_rec.run_id);
        let step = matched_analysis
            .and_then(|a| {
                a.deciding_step
                    .or_else(|| a.deciding_range.map(|(lo, _)| lo))
                    .or_else(|| a.first_divergence.as_ref().map(|d| d.step))
            })
            .or_else(|| fail_rec.failure.as_ref().and_then(|f| f.step))
            .unwrap_or(fail_rec.steps);
        let from = step.saturating_sub(10);
        let to = step.saturating_add(10);
        let mut next = vec![
            format!("rewind where {} --step {step}{sflag}", fail_rec.run_id),
            format!(
                "rewind events {} --from {from} --to {to}{sflag}",
                fail_rec.run_id
            ),
            format!("rewind replay {}{sflag}", fail_rec.run_id),
            format!("rewind fork {} {step}{sflag}", fail_rec.run_id),
            format!("rewind confirm {}{sflag}", fail_rec.run_id),
            format!("rewind cluster{sflag}"),
        ];
        let retained_pass_id: Option<&str> = matched_analysis
            .and_then(|a| a.first_divergence.as_ref().map(|d| d.passing_run_id.as_str()))
            .filter(|id| {
                matched_analysis.and_then(|a| a.passing_fork_run_id.as_deref()) == Some(*id)
                    || outcome.batch.retained_passing.iter().any(|r| r.run_id == *id)
            })
            .or_else(|| matched_analysis.and_then(|a| a.passing_fork_run_id.as_deref()))
            .or_else(|| {
                outcome
                    .batch
                    .retained_passing
                    .first()
                    .map(|r| r.run_id.as_str())
            });
        if let Some(pass_id) = retained_pass_id {
            next.push(format!("rewind diff-runs {pass_id} {}{sflag}", fail_rec.run_id));
        }
        if outcome
            .batch
            .failed_runs
            .iter()
            .any(has_order_or_state_leak_signal)
            && !target_str.is_empty()
        {
            let mut extra = String::new();
            if let Some(tos) = outcome
                .batch
                .failed_runs
                .iter()
                .find_map(|r| r.perturbations.test_order_seed)
            {
                extra.push_str(&format!(" --test-order-seed {tos}"));
            }
            if outcome
                .batch
                .failed_runs
                .iter()
                .any(|r| r.perturbations.check_state_leak)
            {
                extra.push_str(" --check-state-leak");
            }
            if outcome
                .batch
                .failed_runs
                .iter()
                .any(|r| r.perturbations.check_static_mutation)
            {
                extra.push_str(" --check-static-mutation");
            }
            next.push(format!("rewind bisect-order{extra}{sflag} -- {quoted_target}"));
        }
        next
    } else if !outcome.harness_error_runs.is_empty() {
        let triage_cmd = if target_str.is_empty() {
            "rewind triage".to_string()
        } else {
            format!("rewind triage -- {quoted_target}")
        };
        vec![
            format!("rewind ls --status harness_error{sflag}"),
            triage_cmd,
        ]
    } else if let Some(cnf) = (!target_str.is_empty())
        .then(|| rewind_core::triage::batch_class_not_found_target(&outcome.batch.records))
        .flatten()
    {
        // Target class never loaded: only compile/classpath fixes help, then re-triage.
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        cnf.remedies(&quoted_target, &cwd)
    } else if let Some(budget_rec) = outcome
        .batch
        .records
        .iter()
        .find(|r| classify_outcome(r) == OutcomeClass::StepBudgetExhausted)
    {
        // Censored by --max-steps: inspect the end of the run for a livelock, or raise the budget.
        let step = budget_rec.steps;
        vec![
            format!("rewind where {} --step {step}{sflag}", budget_rec.run_id),
            format!(
                "rewind events {} --from {} --to {step}{sflag}",
                budget_rec.run_id,
                step.saturating_sub(20)
            ),
        ]
    } else if outcome.outcome_breakdown.target_not_reached > 0
        || outcome.outcome_breakdown.environment_failure > 0
        || outcome.outcome_breakdown.instrumentation_abort > 0
    {
        let triage_cmd = if target_str.is_empty() {
            "rewind triage".to_string()
        } else {
            format!("rewind triage -- {quoted_target}")
        };
        let why_cmd = if target_str.is_empty() {
            format!("rewind why-no-repro{sflag}")
        } else {
            format!("rewind why-no-repro --target {quoted_target}{sflag}")
        };
        vec![why_cmd, triage_cmd, format!("rewind ls{sflag}")]
    } else if outcome.distinct_schedules == 0 && outcome.zero_step_runs > 0 {
        let triage_cmd = if target_str.is_empty() {
            "rewind triage".to_string()
        } else {
            format!("rewind triage -- {quoted_target}")
        };
        vec![triage_cmd, format!("rewind ls{sflag}")]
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
                "exhaustive: max_preemptions={} explored={} pruned_equivalent={} pruned_preemption_bound={} exhaustive_proven={} max_runs={} budget_exhausted={}",
                ex.max_preemptions,
                ex.explored,
                ex.pruned_equivalent,
                ex.pruned_preemption_bound,
                ex.exhaustive_proven,
                ex.max_runs,
                ex.budget_exhausted,
            ),
        )?;
        if keep && !ex.exhaustive_proven && !ex.coverage_gaps.is_empty() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "exhaustive coverage NOT certified: {} run(s) lack a complete decision manifest (first: {})",
                    ex.coverage_gaps.len(),
                    ex.coverage_gaps[0],
                ),
            )?;
        }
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

fn collect_unmanaged_thread_names(outcome: &CheckOutcome) -> Vec<String> {
    let mut names = outcome.unmanaged_thread_names.clone();
    for rec in outcome
        .batch
        .records
        .iter()
        .chain(outcome.harness_error_runs.iter())
    {
        if let Some(rec_names) = &rec.unmanaged_thread_names {
            for name in rec_names {
                if !name.is_empty() && !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
    }
    names
}

fn write_unmanaged_threads_warning(
    outcome: &CheckOutcome,
    out: &mut impl Write,
) -> Result<bool> {
    if outcome.unmanaged_threads_observed == 0 {
        return Ok(true);
    }
    let names = collect_unmanaged_thread_names(outcome);
    if names.is_empty() {
        write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "warning: unmanaged threads observed outside scheduler boundary (count={})",
                outcome.unmanaged_threads_observed
            ),
        )
    } else {
        write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "warning: unmanaged threads observed outside scheduler boundary (count={}, threads=[{}])",
                outcome.unmanaged_threads_observed,
                names.join(", ")
            ),
        )
    }
}

fn write_outcome_breakdown_diagnostics(
    breakdown: &OutcomeBreakdown,
    records: &[RunRecord],
    out: &mut impl Write,
) -> Result<bool> {
    let mut keep = true;
    if let Some(note) = rewind_core::schema::step_budget_exhausted_guidance(records) {
        keep = write_line_ignoring_broken_pipe(out, format_args!("{note}"))?;
    }
    if keep && breakdown.instrumentation_abort > 0 {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{} instrumentation aborts (worker instrumentation aborted; excluded from validRuns)",
                breakdown.instrumentation_abort
            ),
        )?;
    }
    if keep && breakdown.environment_failure > 0 {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{} environment failures (infra/port/timeout collision; excluded from validRuns)",
                breakdown.environment_failure
            ),
        )?;
        if keep {
            if let Some(line) = rewind_cli_common::commands::first_environment_failure_line(records) {
                keep = write_line_ignoring_broken_pipe(out, format_args!("{line}"))?;
            }
        }
    }
    if keep && breakdown.target_not_reached > 0 {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{} target-not-reached runs (target test never executed; excluded from validRuns)",
                breakdown.target_not_reached
            ),
        )?;
        if keep {
            if let Some(line) = rewind_core::schema::no_tests_executed_guidance(records) {
                keep = write_line_ignoring_broken_pipe(out, format_args!("{line}"))?;
            }
        }
    }
    Ok(keep)
}

#[cfg(test)]
fn write_unified_check_output(
    outcome: &CheckOutcome,
    runtime: RuntimeKind,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    write_unified_check_output_with_signature(outcome, runtime, next, None, json_mode, out)
}

fn aggregate_fault_telemetry(outcome: &CheckOutcome) -> Option<FaultTelemetry> {
    let records = if outcome.batch.records.is_empty() {
        outcome.batch.failed_runs.as_slice()
    } else {
        outcome.batch.records.as_slice()
    };

    let mut any_present = false;
    let mut configured = false;
    let mut rule_count = 0usize;
    let mut target_call_reached = false;
    let mut target_call_count = 0u64;
    let mut fault_matched = false;
    let mut fault_match_count = 0u64;
    let mut fault_injected = false;
    let mut fault_inject_count = 0u64;
    let mut matched_rules_set = BTreeSet::new();
    let mut observed_calls_set = BTreeSet::new();

    for rec in records {
        if let Some(ft) = &rec.fault_telemetry {
            any_present = true;
            configured |= ft.configured;
            rule_count = rule_count.max(ft.rule_count);
            target_call_reached |= ft.target_call_reached;
            target_call_count = target_call_count.saturating_add(ft.target_call_count);
            fault_matched |= ft.fault_matched;
            fault_match_count = fault_match_count.saturating_add(ft.fault_match_count);
            fault_injected |= ft.fault_injected;
            fault_inject_count = fault_inject_count.saturating_add(ft.fault_inject_count);
            for rule in &ft.matched_rules {
                if !rule.is_empty() {
                    matched_rules_set.insert(rule.clone());
                }
            }
            for call in &ft.observed_calls {
                if !call.is_empty() {
                    observed_calls_set.insert(call.clone());
                }
            }
        }
    }

    if !any_present {
        if let Some(ft) = outcome
            .why_no_repro
            .as_ref()
            .and_then(|w| w.fault_telemetry.as_ref())
        {
            return Some(ft.clone());
        }
        return None;
    }

    Some(FaultTelemetry {
        configured,
        rule_count,
        target_call_reached,
        target_call_count,
        fault_matched,
        fault_match_count,
        fault_injected,
        fault_inject_count,
        matched_rules: matched_rules_set.into_iter().collect(),
        observed_calls: observed_calls_set.into_iter().collect(),
    })
}

fn collect_missing_prerequisites(
    outcome: &CheckOutcome,
    fault_telemetry: Option<&FaultTelemetry>,
) -> Vec<MissingPrerequisite> {
    let mut results = Vec::new();
    let mut seen: HashSet<(PrerequisiteKind, String)> = HashSet::new();

    if let Some(why) = &outcome.why_no_repro {
        for prereq in &why.missing_prerequisites {
            let key = (prereq.kind, prereq.service_hint.to_ascii_lowercase());
            if seen.insert(key) {
                results.push(prereq.clone());
            }
        }
    }

    let records = if outcome.batch.records.is_empty() {
        outcome.batch.failed_runs.as_slice()
    } else {
        outcome.batch.records.as_slice()
    };
    let target_call_reached = fault_telemetry.is_some_and(|ft| ft.target_call_reached);

    let mut corpus = String::new();
    for rec in records {
        if let Some(ref f) = rec.failure {
            match (f.kind.trim(), f.message.trim()) {
                (k, m) if !k.is_empty() && !m.is_empty() => {
                    corpus.push_str(k);
                    corpus.push_str(": ");
                    corpus.push_str(m);
                    corpus.push('\n');
                }
                (_, m) if !m.is_empty() => {
                    corpus.push_str(m);
                    corpus.push('\n');
                }
                (k, _) if !k.is_empty() => {
                    corpus.push_str(k);
                    corpus.push('\n');
                }
                _ => {}
            }
        }
        if let Some(ref b) = rec.first_blocker {
            if let Some(ex) = b.exception_type.as_deref() {
                if !ex.trim().is_empty() {
                    corpus.push_str(ex.trim());
                    corpus.push('\n');
                }
            }
            if !b.message.trim().is_empty() {
                corpus.push_str(b.message.trim());
                corpus.push('\n');
            }
        }
    }

    if !corpus.is_empty() {
        for prereq in detect_missing_prerequisites(&corpus, target_call_reached) {
            let key = (prereq.kind, prereq.service_hint.to_ascii_lowercase());
            if seen.insert(key) {
                results.push(prereq);
            }
        }
    }

    results
}

fn write_unified_check_output_with_signature(
    outcome: &CheckOutcome,
    runtime: RuntimeKind,
    next: &[String],
    expected_sig: Option<&ExpectedSignature>,
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    let total = outcome.batch.records.len();
    let distinct = outcome.distinct_schedules;
    let breakdown = outcome.outcome_breakdown;
    let failed_count = breakdown.target_failure;
    let harness_error_count = breakdown.harness_error;
    let passed_count = breakdown.target_pass;
    let valid_runs = breakdown.valid_runs();
    let sig_failures = signature_failures(outcome);
    let signature_matched_runs = sig_failures.matched;
    let unmatched_failures = sig_failures.unmatched;
    let perturbation_induced_failures = outcome
        .batch
        .records
        .iter()
        .filter(|r| r.perturbation_induced == Some(true))
        .count();
    let original_race_failures = outcome
        .batch
        .records
        .iter()
        .filter(|r| {
            classify_outcome(r) == OutcomeClass::TargetFailure
                && r.perturbation_induced != Some(true)
        })
        .count();
    // With a signature: the expected failure only; a non-matching one is shown as "other".
    let first_failure = sig_failures.expected;
    let shown_failure = first_failure.or(sig_failures.other);
    let has_non_replayable = outcome.batch.failed_runs.iter().any(|r| !r.is_replayable())
        || outcome.batch.records.iter().any(|r| !r.is_replayable())
        || outcome.harness_error_runs.iter().any(|r| !r.is_replayable());
    let non_replayable_note = if has_non_replayable {
        " (non-replayable: unmanaged block)"
    } else {
        ""
    };
    let fault_telemetry = aggregate_fault_telemetry(outcome);
    let missing_prerequisites =
        collect_missing_prerequisites(outcome, fault_telemetry.as_ref());
    let coverage = rewind_core::coverage::summarize(outcome.batch.records.iter(), |_| None);

    if json_mode {
        let (retained_passing, retained_passing_total, retained_passing_truncated) =
            compact_run_slice_json(&outcome.batch.retained_passing, CHECK_JSON_MAX_RUNS);
        let (failed_runs, failed_runs_total, failed_runs_truncated) =
            compact_run_slice_json(&outcome.batch.failed_runs, CHECK_JSON_MAX_RUNS);
        let mut val = json!({
            "runtime": runtime.to_string(),
            "totalSchedules": total,
            "distinctSchedules": distinct,
            "zeroStepRuns": outcome.zero_step_runs,
            "validRuns": valid_runs,
            "passed": passed_count,
            "failed": failed_count,
            "harnessErrors": harness_error_count,
            "outcomeBreakdown": &breakdown,
            "firstFailure": first_failure.map(compact_run_record_json),
            "analysis": outcome.analysis.as_ref(),
            "exhaustive": outcome.exhaustive.as_ref().map(compact_exhaustive_json),
            "guided": outcome.guided.as_ref(),
            "clustering": outcome.clustering.as_ref(),
            "retainedPassing": retained_passing,
            "failedRuns": failed_runs,
            "next": next,
        });
        if let Some(obj) = val.as_object_mut() {
            if retained_passing_truncated {
                obj.insert(
                    "retainedPassingTotal".to_string(),
                    json!(retained_passing_total),
                );
                obj.insert("retainedPassingTruncated".to_string(), json!(true));
            }
            if failed_runs_truncated {
                obj.insert("failedRunsTotal".to_string(), json!(failed_runs_total));
                obj.insert("failedRunsTruncated".to_string(), json!(true));
            }
            if signature_matched_runs > 0 || expected_sig.is_some() {
                obj.insert(
                    "signatureMatchedRuns".to_string(),
                    json!(signature_matched_runs),
                );
            }
            if unmatched_failures > 0 || expected_sig.is_some() {
                obj.insert("unmatchedFailures".to_string(), json!(unmatched_failures));
            }
            if let Some(other) = sig_failures.other {
                obj.insert(
                    "firstUnmatchedFailure".to_string(),
                    compact_run_record_json(other),
                );
                if first_failure.is_none() {
                    obj.insert(
                        "signatureNote".to_string(),
                        json!(NO_SIGNATURE_MATCH_NOTE),
                    );
                }
            }
            if perturbation_induced_failures > 0 || expected_sig.is_some() {
                obj.insert(
                    "perturbationInducedFailures".to_string(),
                    json!(perturbation_induced_failures),
                );
            }
            if original_race_failures > 0 || expected_sig.is_some() {
                obj.insert(
                    "originalRaceFailures".to_string(),
                    json!(original_race_failures),
                );
            }
            if breakdown.target_failure == 0 {
                if let Some(why) = &outcome.why_no_repro {
                    obj.insert("whyNoRepro".to_string(), serde_json::to_value(why)?);
                }
            }
            if !outcome.harness_error_runs.is_empty() {
                let (harness_error_runs, harness_total, harness_truncated) =
                    compact_run_slice_json(&outcome.harness_error_runs, CHECK_JSON_MAX_RUNS);
                obj.insert(
                    "harnessErrorRuns".to_string(),
                    Value::Array(harness_error_runs),
                );
                if harness_truncated {
                    obj.insert("harnessErrorRunsTotal".to_string(), json!(harness_total));
                    obj.insert("harnessErrorRunsTruncated".to_string(), json!(true));
                }
            }
            if let Some(bound) = outcome.confidence_bound_95 {
                obj.insert("confidenceBound95".to_string(), json!(bound));
            }
            if let Some(note) =
                rewind_core::schema::step_budget_exhausted_guidance(&outcome.batch.records)
            {
                obj.insert("stepBudgetExhaustedNote".to_string(), json!(note));
            }
            if let Some(rec_seeds) = outcome.recommended_verify_seeds {
                obj.insert("recommendedVerifySeeds".to_string(), json!(rec_seeds));
            }
            if outcome.replayed_prior_failures > 0 {
                obj.insert(
                    "replayedPriorFailures".to_string(),
                    json!(outcome.replayed_prior_failures),
                );
            }
            if !outcome.provenance.prior_failure_reruns.is_empty() {
                obj.insert(
                    "priorFailureReruns".to_string(),
                    serde_json::to_value(&outcome.provenance.prior_failure_reruns)?,
                );
            }
            if !outcome.provenance.calibration_runs.is_empty() {
                obj.insert(
                    "calibrationRuns".to_string(),
                    serde_json::to_value(&outcome.provenance.calibration_runs)?,
                );
            }
            if outcome.unmanaged_threads_observed > 0 {
                obj.insert(
                    "unmanagedThreadsObserved".to_string(),
                    json!(outcome.unmanaged_threads_observed),
                );
            }
            if let Some(ref ft) = fault_telemetry {
                obj.insert("faultTelemetry".to_string(), serde_json::to_value(ft)?);
            }
            if !coverage.is_empty() {
                obj.insert(
                    "instrumentationGaps".to_string(),
                    serde_json::to_value(&coverage)?,
                );
            }
            if !missing_prerequisites.is_empty() {
                obj.insert(
                    "missingPrerequisites".to_string(),
                    serde_json::to_value(&missing_prerequisites)?,
                );
            }
        }
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        let mut keep = true;
        if outcome.replayed_prior_failures > 0 {
            let prior_seeds: Vec<String> = if !outcome.replayed_prior_seeds.is_empty() {
                outcome
                    .replayed_prior_seeds
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            } else {
                outcome
                    .batch
                    .records
                    .iter()
                    .take(outcome.replayed_prior_failures)
                    .map(|r| r.seed.to_string())
                    .collect()
            };
            let reruns = &outcome.provenance.prior_failure_reruns;
            let tally = if reruns.is_empty() {
                String::new()
            } else {
                use rewind_core::runner::PriorRerunOutcome as P;
                let n = |o: P| reruns.iter().filter(|r| r.outcome == o).count();
                format!(
                    ": {} failed again with the same schedule, {} failed again with a different schedule, {} passed, {} invalid",
                    n(P::FailedAgainSameSchedule),
                    n(P::FailedAgainDifferentSchedule),
                    n(P::Passed),
                    n(P::Invalid)
                )
            };
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "re-ran {} previously failing (seed, strategy) pair(s) first (seeds: {}){}",
                    outcome.replayed_prior_failures,
                    prior_seeds.join(", "),
                    tally
                ),
            )?;
        }
        for cal in &outcome.provenance.calibration_runs {
            if let (true, Some(reason)) = (keep, cal.aborted_reason.as_deref()) {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("batch stopped: {reason} (run {})", cal.run_id),
                )?;
            }
        }

        if let Some(fail_rec) = shown_failure {
            if keep {
                let harness_note = if harness_error_count > 0 {
                    format!(", {harness_error_count} harness errors")
                } else {
                    String::new()
                };
                let which = if first_failure.is_some() {
                    "first failure"
                } else {
                    "no failure matched the expected signature; first other failure, not the expected one"
                };
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "{total} schedules ({distinct} distinct, {runtime}): {passed_count} passed, {failed_count} failed{harness_note} ({which}: seed {}, run {}){non_replayable_note}",
                        fail_rec.seed, fail_rec.run_id
                    ),
                )?;
            }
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
                // decidingStep belongs to the analysed run only; never print it under another one.
                if let Some(an) = outcome
                    .analysis
                    .as_ref()
                    .filter(|an| an.failing_run_id == fail_rec.run_id)
                {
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
                    if keep {
                        if let Some(w) = &an.confidence_warning {
                            keep = write_line_ignoring_broken_pipe(
                                out,
                                format_args!("warning: {w}"),
                            )?;
                        }
                    }
                }
            }
            if keep {
                if let Some(n) = outcome.recommended_verify_seeds {
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("recommended verify seeds (95% CI): {n}"),
                    )?;
                }
            }
        } else if harness_error_count > 0 {
            if keep {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "{total} schedules ({distinct} distinct, {runtime}): {passed_count} passed, 0 failed, {harness_error_count} harness errors (agent/worker failed before test ran; not a test bug)"
                    ),
                )?;
            }
            if keep {
                if let Some(first_he) = outcome.harness_error_runs.first() {
                    if let Some(failure) = &first_he.failure {
                        keep = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "harness error [{}] (run {}): {}",
                                failure.kind, first_he.run_id, failure.message
                            ),
                        )?;
                    } else {
                        keep = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "harness error (run {}): status={} exit_code={}",
                                first_he.run_id, first_he.status, first_he.exit_code
                            ),
                        )?;
                    }
                }
            }
        } else if distinct == 0 && outcome.zero_step_runs > 0 {
            if keep {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "{total} schedules (0 distinct, {runtime}): {passed_count} passed, 0 failed{non_replayable_note}"
                    ),
                )?;
            }
            if keep
                && !rewind_cli_common::commands::zero_steps_explained_by_environment(&breakdown)
            {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "0 distinct schedules explored (0 scheduling steps recorded — threads may have run outside the managed boundary)"
                    ),
                )?;
            }
        } else {
            let ci_note = if distinct > 0 {
                if let Some(bound) = outcome.confidence_bound_95 {
                    format!(" (95% CI: failure rate < {:.1}%)", bound * 100.0)
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            if keep {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "{total} schedules ({distinct} distinct, {runtime}): {passed_count} passed, 0 failed{ci_note}{non_replayable_note}"
                    ),
                )?;
            }
        }

        if keep {
            keep = write_outcome_breakdown_diagnostics(&breakdown, &outcome.batch.records, out)?;
        }
        if keep {
            if let Some(cnf) =
                rewind_core::triage::batch_class_not_found_target(&outcome.batch.records)
            {
                keep = write_line_ignoring_broken_pipe(out, format_args!("hint: {}", cnf.hint()))?;
            }
        }
        for line in [coverage.uninstrumented_line(), coverage.degraded_line()]
            .into_iter()
            .flatten()
        {
            if keep {
                keep = write_line_ignoring_broken_pipe(out, format_args!("warning: {line}"))?;
            }
        }
        if keep {
            keep = write_unmanaged_threads_warning(outcome, out)?;
        }
        if keep {
            keep = write_check_strategy_and_cluster_summaries(outcome, out)?;
        }
        if keep && (expected_sig.is_some() || signature_matched_runs > 0 || unmatched_failures > 0)
        {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "signature: matched={signature_matched_runs} unmatched_failures={unmatched_failures}"
                ),
            )?;
            if keep && first_failure.is_none() && sig_failures.other.is_some() {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("signature: {NO_SIGNATURE_MATCH_NOTE}"),
                )?;
            }
        }
        if keep && perturbation_induced_failures > 0 {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "perturbation: synthetic_failures={perturbation_induced_failures} original_race_failures={original_race_failures}"
                ),
            )?;
        }
        if keep {
            if let Some(ref ft) = fault_telemetry {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "fault_telemetry: configured={} rules={} target_call_reached={} ({}) fault_matched={} ({}) fault_injected={} ({})",
                        ft.configured,
                        ft.rule_count,
                        ft.target_call_reached,
                        ft.target_call_count,
                        ft.fault_matched,
                        ft.fault_match_count,
                        ft.fault_injected,
                        ft.fault_inject_count,
                    ),
                )?;
                if keep && !ft.matched_rules.is_empty() {
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("  matched_rules: {}", ft.matched_rules.join(", ")),
                    )?;
                }
                if keep && !ft.observed_calls.is_empty() {
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("  observed_calls: {}", ft.observed_calls.join(", ")),
                    )?;
                }
                if keep && ft.configured && !ft.target_call_reached && breakdown.target_failure > 0
                {
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!(
                            "warning: fault injection configured but targeted client call was never reached; failure may be an unrelated setup/prerequisite error"
                        ),
                    )?;
                }
            }
        }
        if keep && !missing_prerequisites.is_empty() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("missing_prerequisites: {}", missing_prerequisites.len()),
            )?;
            for prereq in &missing_prerequisites {
                if !keep {
                    break;
                }
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "  - kind={} service_hint={} occurred_before_target_call={}",
                        prereq.kind, prereq.service_hint, prereq.occurred_before_target_call
                    ),
                )?;
                if keep {
                    keep = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("    suggested_fix: {}", prereq.suggested_fix),
                    )?;
                }
                if keep {
                    if let Some(snippet) = &prereq.replay_spec_snippet {
                        keep = write_line_ignoring_broken_pipe(
                            out,
                            format_args!("    replay_spec_snippet: {snippet}"),
                        )?;
                    }
                }
            }
        }
        let mut printed_footer_next: HashSet<String> = HashSet::new();
        if keep && breakdown.target_failure == 0 {
            if let Some(why) = &outcome.why_no_repro {
                for line in why.render_control_footer() {
                    if let Some(cmd) = line.strip_prefix("next: ") {
                        printed_footer_next.insert(cmd.trim().to_string());
                    }
                    if !write_line_ignoring_broken_pipe(out, format_args!("{line}"))? {
                        keep = false;
                        break;
                    }
                }
            }
        }
        if keep {
            let deduped_next: Vec<String> = next
                .iter()
                .filter(|cmd| !printed_footer_next.contains(cmd.trim()))
                .cloned()
                .collect();
            print_next_pointers(out, &deduped_next)?;
        }
    }

    flush_ignoring_broken_pipe(out)
}

/// Inspect recorded runs across 7 control-plane diagnostics explaining why a bug did not reproduce.
pub fn handle_why_no_repro(args: &WhyNoReproArgs) -> Result<i32> {
    let report = inspect_why_no_repro_with(
        args.store.as_deref(),
        None,
        args.run_id.as_deref(),
        args.target.as_deref(),
        args.capsule.as_deref(),
        args.all_runs,
    )?;

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if args.json {
        let next = report.next_commands.clone();
        let val = attach_next_json(serde_json::to_value(&report)?, next);
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        for line in report.render_human_lines() {
            if !write_line_ignoring_broken_pipe(&mut out, format_args!("{line}"))? {
                flush_ignoring_broken_pipe(&mut out)?;
                return Ok(0);
            }
        }
        print_next_pointers(&mut out, &report.next_commands)?;
    }
    flush_ignoring_broken_pipe(&mut out)?;
    Ok(0)
}

fn format_async_stage(
    loc: Option<&str>,
    thread: Option<&str>,
    step: Option<u64>,
    end_step: Option<u64>,
) -> String {
    if loc.is_none() && thread.is_none() && step.is_none() && end_step.is_none() {
        return "<none>".to_string();
    }
    let loc_s = loc.filter(|s| !s.is_empty()).unwrap_or("<unknown>");
    let thread_s = thread.filter(|s| !s.is_empty()).unwrap_or("<unknown>");
    let step_s = match (step, end_step) {
        (Some(s), Some(e)) => format!("{s}..{e}"),
        (Some(s), None) => format!("{s}"),
        (None, Some(e)) => format!("..{e}"),
        (None, None) => "<unknown>".to_string(),
    };
    format!("loc={loc_s} thread={thread_s} step={step_s}")
}

fn emit_where_output(
    snap: &WhereSnapshot,
    store_dir: &Path,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json_mode {
        let mut val = serde_json::to_value(snap)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(store_dir.to_string_lossy().into_owned()),
            );
        }
        let val = attach_next_json(val, next.to_vec());
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    write_line_ignoring_broken_pipe(
        out,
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
    if let Some(ref blocker) = snap.blocker_localization {
        let mut parts = vec![format!(
            "phase={}",
            if blocker.phase.is_empty() {
                "setup"
            } else {
                &blocker.phase
            }
        )];
        if let Some(cls) = blocker.class_name.as_deref().filter(|s| !s.is_empty()) {
            parts.push(format!("class={cls}"));
        }
        if let Some(exc) = blocker.exception_type.as_deref().filter(|s| !s.is_empty()) {
            parts.push(format!("exception={exc}"));
        }
        write_line_ignoring_broken_pipe(
            out,
            format_args!("localization: setup_blocker ({})", parts.join(", ")),
        )?;
        if !blocker.message.is_empty() {
            write_line_ignoring_broken_pipe(out, format_args!("blocker: {}", blocker.message))?;
        }
        if let Some(stack_top) = blocker.stack_top.as_deref().filter(|s| !s.is_empty()) {
            write_line_ignoring_broken_pipe(out, format_args!("stack_top: {stack_top}"))?;
        }
    } else if let Some(ev) = &snap.event_at_step {
        write_line_ignoring_broken_pipe(
            out,
            format_args!("at step {}: {}", ev.step, format_event_summary(ev)),
        )?;
    }
    if !snap.threads.is_empty() {
        write_line_ignoring_broken_pipe(out, format_args!("threads ({}):", snap.threads.len()))?;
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
                out,
                format_args!(
                    "  {tid}: {:?}{}{}, op={} loc={loc}",
                    st.state, held, waiting, st.last_op
                ),
            )?;
        }
    }
    if !snap.connections.is_empty() {
        write_line_ignoring_broken_pipe(
            out,
            format_args!("connections ({}):", snap.connections.len()),
        )?;
        for (conn_id, c) in &snap.connections {
            let state = if c.state.is_empty() {
                "<unknown>"
            } else {
                &c.state
            };
            let origin = if c.reused {
                format!("reused ({}x)", c.reuse_count)
            } else {
                "new".to_string()
            };
            let authority = if c.authority.is_empty() {
                "<unknown>"
            } else {
                &c.authority
            };
            let logical_port = c
                .logical_port
                .map(|p| format!(" logical_port={p}"))
                .unwrap_or_default();
            let local_port = c
                .local_port
                .map(|p| format!(" local_port={p}"))
                .unwrap_or_default();
            let owner = c
                .owner_thread
                .as_deref()
                .map(|t| format!(" owner={t}"))
                .unwrap_or_default();
            let idle_age = c
                .idle_age_ms
                .map(|ms| format!(" idle_age={ms}ms"))
                .unwrap_or_default();
            let op = if c.last_op.is_empty() {
                "<unknown>"
            } else {
                &c.last_op
            };
            let loc = if c.last_loc.is_empty() {
                "<unknown>"
            } else {
                &c.last_loc
            };
            write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  {conn_id}: state={state} origin={origin} authority={authority}{logical_port}{local_port}{owner}{idle_age} op={op} loc={loc}"
                ),
            )?;
        }
    }
    if !snap.async_chains.is_empty() {
        const MAX_COMPLETED_ASYNC_CHAINS: usize = 15;
        write_line_ignoring_broken_pipe(
            out,
            format_args!("async chains ({}):", snap.async_chains.len()),
        )?;

        let chain_last_step = |ch: &rewind_core::where_state::AsyncChainSnapshot| -> u64 {
            [
                ch.callback_end_step,
                ch.callback_start_step,
                ch.completed_step,
                ch.registered_step,
            ]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(0)
        };

        let mut active_chains = Vec::new();
        let mut completed_chains = Vec::new();
        for ch in snap.async_chains.values() {
            if matches!(ch.state.as_str(), "completed" | "finished") {
                completed_chains.push(ch);
            } else {
                active_chains.push(ch);
            }
        }

        let hidden_completed = completed_chains
            .len()
            .saturating_sub(MAX_COMPLETED_ASYNC_CHAINS);
        if hidden_completed > 0 {
            completed_chains.sort_by(|a, b| {
                chain_last_step(b)
                    .cmp(&chain_last_step(a))
                    .then_with(|| b.chain_id.cmp(&a.chain_id))
            });
            completed_chains.truncate(MAX_COMPLETED_ASYNC_CHAINS);
            completed_chains.sort_by(|a, b| {
                chain_last_step(a)
                    .cmp(&chain_last_step(b))
                    .then_with(|| a.chain_id.cmp(&b.chain_id))
            });
        }

        for ch in active_chains.into_iter().chain(completed_chains) {
            let chain_id = &ch.chain_id;
            let state = if ch.state.is_empty() {
                "<unknown>"
            } else {
                &ch.state
            };
            let stage_op = if ch.stage_op.is_empty() {
                "<unknown>"
            } else {
                &ch.stage_op
            };
            let reg = format_async_stage(
                ch.registered_at.as_deref(),
                ch.registered_thread.as_deref(),
                ch.registered_step,
                None,
            );
            let comp = format_async_stage(
                ch.completed_at.as_deref(),
                ch.completed_thread.as_deref(),
                ch.completed_step,
                None,
            );
            let exec = format_async_stage(
                ch.executed_at.as_deref(),
                ch.executed_thread.as_deref(),
                ch.callback_start_step,
                ch.callback_end_step,
            );
            write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "  {chain_id}: state={state} stage_op={stage_op} registered=({reg}) completed=({comp}) executed=({exec})"
                ),
            )?;
        }
        if hidden_completed > 0 {
            write_line_ignoring_broken_pipe(
                out,
                format_args!("  ... and {hidden_completed} more completed async chain(s)"),
            )?;
        }
    }
    if !snap.surrounding_events.is_empty() {
        write_line_ignoring_broken_pipe(out, format_args!("surrounding events:"))?;
        for ev in &snap.surrounding_events {
            let marker = if ev.step == snap.step { ">" } else { " " };
            write_line_ignoring_broken_pipe(
                out,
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
            out,
            format_args!("failure [{}]: {}", failure.kind, failure.message),
        )?;
    }
    print_next_pointers(out, next)?;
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
    emit_where_output(&snap, &store_dir, &next, args.json, &mut out)?;
    Ok(0)
}

pub fn handle_events_unified(args: &EventsArgs) -> Result<i32> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    handle_events_unified_to(args, &mut out)
}

fn handle_events_unified_to(args: &EventsArgs, out: &mut impl Write) -> Result<i32> {
    let (_store, rec, run_dir, store_dir) =
        resolve_store_for_run(&args.run_id, args.store.as_deref(), None)?;

    let kind_filter = match &args.kind {
        Some(k) => match EventKind::from_str_name(k) {
            Some(parsed) => Some(parsed),
            None => bail!("unknown event kind '{k}'"),
        },
        None => None,
    };

    let keep = |ev: &CanonicalEvent| {
        args.from.map_or(true, |from| ev.step >= from)
            && args.to.map_or(true, |to| ev.step <= to)
            && args.thread.as_ref().map_or(true, |tid| &ev.tid == tid)
            && kind_filter.map_or(true, |kind| ev.kind == kind)
    };
    // Stream the log (same validation and errors as `read_run_events`), retaining only matches.
    let mut filtered: Vec<CanonicalEvent> = Vec::new();
    rewind_core::events::for_each_validated_event(&run_dir.join("events.jsonl"), |ev| {
        if keep(&ev) {
            filtered.push(ev);
        }
    })?;

    let total_events = apply_events_limit(&mut filtered, args.limit);

    let focus_step = filtered
        .iter()
        .rev()
        .find(|ev| ev.kind != EventKind::RunEnd)
        .map(|ev| ev.step)
        .or_else(|| rec.failure.as_ref().and_then(|f| f.step))
        .or(args.from)
        .or_else(|| filtered.last().map(|ev| ev.step))
        .unwrap_or(rec.steps);
    let sflag = store_flag(args.store.as_deref());
    let next = vec![format!(
        "rewind where {} --step {focus_step}{sflag}",
        rec.run_id
    )];

    if args.json {
        let mut val = json!({
            "runId": rec.run_id,
            "storeDir": store_dir.to_string_lossy(),
            "count": filtered.len(),
            "events": filtered,
            "next": next,
        });
        if let Some(total) = total_events {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("totalEvents".to_string(), json!(total));
                obj.insert("truncated".to_string(), json!(true));
            }
        }
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        let mut keep = true;
        for ev in &filtered {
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
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "... ({} of {} events shown; raise --limit or narrow --from/--to)",
                        filtered.len(),
                        total
                    ),
                )?;
            }
        }
        if keep {
            print_next_pointers(out, &next)?;
        }
    }

    flush_ignoring_broken_pipe(out)?;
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
    write_unified_replay_output(outcome, &next, json_mode, &mut out)?;

    if identical {
        Ok(0)
    } else if rec.status == RunStatus::Divergence {
        Ok(2)
    } else {
        Ok(1)
    }
}

fn write_unified_replay_output(
    outcome: &ReplayOutcome,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    let rec = &outcome.run;
    let identical = outcome.identical;
    let non_replayable_note =
        if !rec.is_replayable() || outcome.parent_replayable == Some(false) {
            " (non-replayable: unmanaged block)"
        } else {
            ""
        };
    if json_mode {
        let mut val = json!({
            "identical": identical,
            "parentRunId": outcome.parent_run_id,
            "storeDir": outcome.store_dir.to_string_lossy(),
            "run": compact_run_record_json(rec),
            "next": next,
        });
        if let Some(drift) = &outcome.inputs_drift {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("inputsDrift".to_string(), serde_json::to_value(drift)?);
            }
        }
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        let mut keep = if identical {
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
        } else if let Some(failure) = &rec.failure {
            eprintln!(
                "replay error (run {}): {}{non_replayable_note}",
                rec.run_id, failure.message
            );
            true
        } else if !non_replayable_note.is_empty() {
            write_line_ignoring_broken_pipe(
                out,
                format_args!("replay status {} (run {}){non_replayable_note}", rec.status, rec.run_id),
            )?
        } else {
            true
        };
        if keep {
            if let Some(drift) = &outcome.inputs_drift {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "warning: inputsDrift: parent={} current={}",
                        drift.parent_inputs_hash, drift.current_inputs_hash
                    ),
                )?;
            }
        }
        if keep {
            print_next_pointers(out, next)?;
        }
    }
    flush_ignoring_broken_pipe(out)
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
        let mut val = compact_run_record_json(rec);
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDir".to_string(),
                Value::String(outcome.store_dir.to_string_lossy().into_owned()),
            );
            if let Some(drift) = &outcome.inputs_drift {
                obj.insert("inputsDrift".to_string(), serde_json::to_value(drift)?);
            }
        }
        let val = attach_next_json(val, next);
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
    } else {
        let mut keep = write_line_ignoring_broken_pipe(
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
        )?;
        if keep {
            if let Some(failure) = &rec.failure {
                keep = write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!("failure [{}]: {}", failure.kind, failure.message),
                )?;
            }
        }
        if keep {
            if let Some(drift) = &outcome.inputs_drift {
                keep = write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!(
                        "warning: inputsDrift: parent={} current={}",
                        drift.parent_inputs_hash, drift.current_inputs_hash
                    ),
                )?;
            }
        }
        if keep {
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

        Ok(
            if res.failed_runs.is_empty() && res.outcome_breakdown.invalid_runs() == 0 {
                0
            } else {
                1
            },
        )
}

/// The original `check-build` request as a command line, with `seeds` (and, when given, the init
/// script) replaced. Snapshot options are not repeated.
fn check_build_retry_command(args: &CheckBuildArgs, seeds: u64, init_script: Option<&str>) -> String {
    let mut parts: Vec<String> = vec!["rewind".into(), "check-build".into()];
    if args.dir != Path::new(".") {
        parts.push(format!("--dir {}", shell_quote_arg(&args.dir.to_string_lossy())));
    }
    parts.push(format!("--seeds {seeds}"));
    if args.base_seed != 0 {
        parts.push(format!("--base-seed {}", args.base_seed));
    }
    for f in &args.output_files {
        parts.push(format!("--output-file {}", shell_quote_arg(f)));
    }
    let scrubber = rewind_core::bazel_wrap::SecretScrubber::from_ambient_env();
    for g in scrubber.scrub_argv(&args.gradle_args) {
        parts.push(format!("--gradle-arg={}", shell_quote_arg(&g)));
    }
    for (on, flag) in [
        (args.stop_on_conflict, "--stop-on-conflict"),
        (args.pairwise, "--pairwise"),
        (args.targeted, "--targeted"),
        (args.parallel_clones, "--parallel-clones"),
        (args.keep_stale_outputs, "--keep-stale-outputs"),
        (args.vm_offline, "--vm-offline"),
    ] {
        if on {
            parts.push(flag.to_string());
        }
    }
    if let Some(j) = args.jobs {
        parts.push(format!("--jobs {j}"));
    }
    if let Some(placeholder) = init_script {
        parts.push(format!("--init-script {placeholder}"));
    } else if let Some(p) = &args.init_script {
        parts.push(format!("--init-script {}", shell_quote_arg(&p.to_string_lossy())));
    } else if args.no_init_script {
        parts.push("--no-init-script".to_string());
    }
    if let Some(v) = args.jdk_vendor.and_then(|v| v.to_possible_value()) {
        parts.push(format!("--jdk-vendor {}", v.get_name()));
    }
    if let Some(v) = args.jdk_version {
        parts.push(format!("--jdk-version {v}"));
    }
    if args.json {
        parts.push("--json".to_string());
    }
    parts.push("--".to_string());
    parts.extend(args.tasks.iter().map(|t| shell_quote_arg(t)));
    parts.join(" ")
}

pub fn handle_check_build(args: &CheckBuildArgs) -> Result<i32> {
    if let Some(ver) = args.jdk_version {
        rewind_core::jdk_toolchain::validate_jdk_version(ver)?;
    }
    let mut snapshot = args.snapshot.to_run_config();
    snapshot.jdk_vendor = args
        .jdk_vendor
        .map(|v| rewind_core::jdk_toolchain::JdkVendor::from(v).as_str().to_string());
    snapshot.jdk_version = args.jdk_version;

    // Without an explicit or installed init script, fall back to the copy embedded in this binary
    // (core still prefers the build's own dev.rewind.jvm and any installed script over it).
    let init_script_fallback = if args.no_init_script
        || args.init_script.is_some()
        || rewind_core::gradle::resolve_rewind_gradle_init_script().is_some()
    {
        None
    } else {
        match crate::skills::materialize_check_build_init_script(
            &crate::skills::default_gradle_init_cache_root(),
        ) {
            Ok(p) => p.map(|p| p.to_string_lossy().into_owned()),
            Err(err) => {
                eprintln!("warning: could not extract the embedded rewind init script: {err:#}");
                None
            }
        }
    };

    let options = CheckBuildOptions {
        init_script: args
            .init_script
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        no_init_script: args.no_init_script,
        init_script_fallback,
        keep_stale_outputs: args.keep_stale_outputs,
    };
    let report = run_gradle_check_build_with_options(
        &GradleCheckBuildParams {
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
            snapshot,
            vm_offline: args.vm_offline,
            targeted: args.targeted,
        },
        &options,
    )?;

    let dir_arg = if args.dir == Path::new(".") {
        String::new()
    } else {
        format!(" --dir {}", shell_quote_arg(&args.dir.to_string_lossy()))
    };
    let has_issue = report.failed > 0 || report.output_variants > 1;
    let unverified = matches!(
        report.status,
        CheckBuildStatus::NotVerified | CheckBuildStatus::HarnessError
    );
    let next = if report.status == CheckBuildStatus::NotVerified && !report.task_order_verified {
        vec![check_build_retry_command(
            args,
            args.seeds,
            Some("<rewind-init.gradle.kts>"),
        )]
    } else if report.status == CheckBuildStatus::NotVerified {
        vec![check_build_retry_command(args, args.seeds, None)]
    } else if has_issue {
        let mut next: Vec<String> = report
            .output_diffs
            .iter()
            .map(|d| {
                format!(
                    "rewind diff-artifacts {} {}",
                    shell_quote_arg(&d.variant_a),
                    shell_quote_arg(&d.variant_b)
                )
            })
            .collect();
        if next.is_empty() {
            next.push(format!("rewind diagnose{dir_arg}"));
        }
        next.push(check_build_retry_command(args, args.seeds.max(20), None));
        next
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
                "check-build [{}]: {}/{} seeds passed, {} failed, {} unique task orders, {} output variants ({} ms; plugin: {})",
                report.status.as_str(),
                report.passed,
                report.total_seeds,
                report.failed,
                report.unique_task_orders,
                report.output_variants,
                report.total_duration_ms,
                report.plugin_source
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
                let shared = if pair.shared_paths.is_empty() {
                    String::new()
                } else {
                    format!(" [both touch {}]", pair.shared_paths.join(", "))
                };
                if report.failed == 0 {
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!(
                            "  {} -> {} (variant A in {} seeds, variant B in {} seeds when reversed){shared}",
                            pair.earlier_in_pass, pair.later_in_pass, pair.pass_count, pair.fail_count
                        ),
                    )?;
                } else {
                    write_line_ignoring_broken_pipe(
                        &mut out,
                        format_args!(
                            "  {} -> {} (passed {}x, failed {}x when reversed){shared}",
                            pair.earlier_in_pass, pair.later_in_pass, pair.pass_count, pair.fail_count
                        ),
                    )?;
                }
            }
        }
        for d in &report.output_diffs {
            write_line_ignoring_broken_pipe(
                &mut out,
                format_args!(
                    "output {}: seeds {:?} vs {:?}{} [{}]",
                    d.path,
                    d.seeds_a,
                    d.seeds_b,
                    if d.same_order_differs {
                        " (same task order, different bytes)"
                    } else {
                        ""
                    },
                    d.categories.join(", ")
                ),
            )?;
            for e in &d.entries {
                write_line_ignoring_broken_pipe(
                    &mut out,
                    format_args!("  {} {}: {}", e.kind, e.path, e.detail),
                )?;
            }
        }
        write_line_ignoring_broken_pipe(&mut out, format_args!("diagnosis: {}", report.diagnosis))?;
        print_next_pointers(&mut out, &next)?;
    }
    flush_ignoring_broken_pipe(&mut out)?;

    Ok(if unverified {
        2
    } else if has_issue {
        1
    } else {
        0
    })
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
        let runs: Vec<Value> = res.runs.iter().map(compact_run_record_json).collect();
        let val = json!({
            "storeDir": res.primary_store_dir.to_string_lossy(),
            "searchedStores": searched,
            "count": res.runs.len(),
            "runs": runs,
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
        if target_run.status.is_harness_error() {
            return vec![
                format!("rewind triage --run-id {}{sflag}", target_run.run_id),
                format!("rewind ls --status harness_error{sflag}"),
            ];
        }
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
            "--targeted",
            "--parallel-clones",
            "--jobs",
            "4",
            "--",
            ":a:taskA",
            ":b:taskB",
        ])
        .unwrap();
        assert!(parsed.args.pairwise);
        assert!(parsed.args.targeted);
        assert!(parsed.args.parallel_clones);
        assert_eq!(parsed.args.jobs, Some(4));
        assert_eq!(
            parsed.args.tasks,
            vec![":a:taskA".to_string(), ":b:taskB".to_string()]
        );

        let defaults = Wrap::try_parse_from(["check-build"]).unwrap();
        assert!(!defaults.args.pairwise);
        assert!(!defaults.args.targeted);
        assert!(!defaults.args.parallel_clones);
        assert_eq!(defaults.args.jobs, None);
        assert!(!defaults.args.keep_stale_outputs);
        assert!(!defaults.args.no_init_script);
        assert!(defaults.args.init_script.is_none());
    }

    #[test]
    fn check_build_retry_command_keeps_original_options() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: CheckBuildArgs,
        }

        let argv = [
            "check-build",
            "--dir",
            "/tmp/my proj",
            "--seeds",
            "4",
            "--output-file",
            "build/libs/app.jar",
            "--gradle-arg=-I",
            "--gradle-arg=/x/init.gradle",
            "--keep-stale-outputs",
            "--no-init-script",
            "--",
            "pack",
        ];
        let parsed = Wrap::try_parse_from(argv).unwrap();
        assert!(parsed.args.keep_stale_outputs && parsed.args.no_init_script);
        let cmd = check_build_retry_command(&parsed.args, 20, None);
        assert_eq!(
            cmd,
            "rewind check-build --dir '/tmp/my proj' --seeds 20 --output-file build/libs/app.jar --gradle-arg=-I --gradle-arg=/x/init.gradle --keep-stale-outputs --no-init-script -- pack"
        );
        // The command parses back to the same request with only the seed budget changed.
        let words: Vec<String> = vec![
            "check-build", "--dir", "/tmp/my proj", "--seeds", "20", "--output-file",
            "build/libs/app.jar", "--gradle-arg=-I", "--gradle-arg=/x/init.gradle",
            "--keep-stale-outputs", "--no-init-script", "--", "pack",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let again = Wrap::try_parse_from(words).unwrap();
        assert_eq!(again.args.gradle_args, parsed.args.gradle_args);
        assert_eq!(again.args.output_files, parsed.args.output_files);
        assert_eq!(again.args.seeds, 20);

        let with_script = check_build_retry_command(&parsed.args, 4, Some("<rewind-init.gradle.kts>"));
        assert!(with_script.contains("--init-script <rewind-init.gradle.kts>"));
        assert!(!with_script.contains("--no-init-script"));
        assert!(Wrap::try_parse_from(["check-build", "--init-script", "a", "--no-init-script"]).is_err());
    }

    #[test]
    fn check_build_args_parses_snapshot_vm_offline_and_jdk_flags() {
        use clap::Parser;
        use rewind_cli_common::cli::CliSnapshotMode;
        use rewind_core::jdk_toolchain::JdkVendor;
        use rewind_core::snapshot::SnapshotMode;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: CheckBuildArgs,
        }

        let parsed = Wrap::try_parse_from([
            "check-build",
            "--snapshot-mode",
            "vm",
            "--criu-vm",
            "rewind-criu",
            "--snapshot-threshold-steps",
            "250",
            "--vm-offline",
            "--jdk-vendor",
            "zulu-crac",
            "--jdk-version",
            "21",
            "--",
            "check",
        ])
        .unwrap();

        assert_eq!(parsed.args.snapshot.snapshot_mode, CliSnapshotMode::Vm);
        assert_eq!(parsed.args.snapshot.criu_vm.as_deref(), Some("rewind-criu"));
        assert_eq!(parsed.args.snapshot.snapshot_threshold_steps, Some(250));
        assert!(parsed.args.vm_offline);
        assert_eq!(parsed.args.jdk_vendor, Some(CliJdkVendor::ZuluCrac));
        assert_eq!(parsed.args.jdk_version, Some(21));

        let mut cfg = parsed.args.snapshot.to_run_config();
        cfg.jdk_vendor = parsed
            .args
            .jdk_vendor
            .map(|v| JdkVendor::from(v).as_str().to_string());
        cfg.jdk_version = parsed.args.jdk_version;
        assert_eq!(cfg.mode, SnapshotMode::Vm);
        assert_eq!(cfg.criu_vm.as_deref(), Some("rewind-criu"));
        assert_eq!(cfg.threshold_steps, Some(250));
        assert_eq!(cfg.jdk_vendor.as_deref(), Some("zulu-crac"));
        assert_eq!(cfg.jdk_version, Some(21));

        let defaults = Wrap::try_parse_from(["check-build"]).unwrap();
        assert_eq!(defaults.args.snapshot.snapshot_mode, CliSnapshotMode::None);
        assert_eq!(defaults.args.snapshot.criu_vm, None);
        assert_eq!(defaults.args.snapshot.snapshot_threshold_steps, None);
        assert!(!defaults.args.vm_offline);
        assert_eq!(defaults.args.jdk_vendor, None);
        assert_eq!(defaults.args.jdk_version, None);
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
    fn unified_check_check_build_and_repro_reject_zero_seeds() {
        use clap::Parser;

        #[derive(Parser)]
        struct CheckWrap {
            #[command(flatten)]
            args: UnifiedCheckArgs,
        }
        #[derive(Parser)]
        struct BuildWrap {
            #[command(flatten)]
            args: CheckBuildArgs,
        }
        #[derive(Parser)]
        struct ReproWrap {
            #[command(flatten)]
            args: crate::repro_cmd::ReproArgs,
        }

        let err = CheckWrap::try_parse_from(["check", "--seeds", "0", "--", "a.B#c"])
            .err()
            .expect("check --seeds 0 must be rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert_eq!(err.exit_code(), 2);
        let err = BuildWrap::try_parse_from(["check-build", "--seeds", "0"])
            .err()
            .expect("check-build --seeds 0 must be rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        let err = ReproWrap::try_parse_from(["repro", "--last", "--seeds", "0"])
            .err()
            .expect("repro --seeds 0 must be rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);

        let ok = CheckWrap::try_parse_from(["check", "--seeds", "1", "--", "a.B#c"]).unwrap();
        assert_eq!(ok.args.check.seeds, 1);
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

        let outcome = CheckOutcome {
            batch: CheckBatchResult {
                records: vec![fail_rec.clone()],
                retained_passing: Vec::new(),
                failed_runs: vec![fail_rec],
            },
            harness_error_runs: Vec::new(),
            outcome_breakdown: OutcomeBreakdown {
                target_failure: 1,
                ..OutcomeBreakdown::default()
            },
            distinct_schedules: 1,
            zero_step_runs: 0,
            confidence_bound_95: None,
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: None,
            exhaustive: Some(ExhaustiveReport {
                max_preemptions: 1,
                max_runs: 256,
                explored: 5,
                pruned_equivalent: 2,
                pruned_equivalent_schedules: 0,
                pruned_preemption_bound: 3,
                exhaustive_proven: false,
                budget_exhausted: false,
                passed: 0,
                failed: 1,
                outcome_breakdown: OutcomeBreakdown::default(),
                records: Vec::new(),
                retained_passing: Vec::new(),
                failed_runs: Vec::new(),
                coverage_gaps: Vec::new(),
            }),
            guided: Some(GuidedReport {
                total_schedules: 4,
                passed: 3,
                failed: 1,
                outcome_breakdown: OutcomeBreakdown::default(),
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
                harness_errors: 0,
                outcome_breakdown: OutcomeBreakdown::default(),
                distinct_bugs: 1,
                clusters: vec![FailureCluster {
                    cluster_id: "cluster-1".to_string(),
                    exception_type: "AssertionError".to_string(),
                    normalized_top_frames: vec!["test.py".to_string()],
                    deciding_step_loc: "test.py:8".to_string(),
                    count: 1,
                    run_ids: vec!["fail1234".to_string()],
                    sample_message: "boom".to_string(),
                    perturbation_induced: false,
                    perturbation_kind: None,
                    signature_matched: None,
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
                perturbation_induced_failures: 0,
                original_race_failures: 0,
                signature_matched_runs: 0,
                unmatched_failures: 0,
            }),
            why_no_repro: None,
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

    fn make_test_record(id: &str, seed: u64, status: RunStatus, steps: u64) -> RunRecord {
        use rewind_core::schema::{
            PerturbationConfig, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
            DEFAULT_VIRTUAL_CPUS,
        };
        RunRecord {
            format_version: 1,
            run_id: id.to_string(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12".to_string(),
            target: "tests/test_app.py::test_fn".to_string(),
            command: vec!["python".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status,
            exit_code: if status.is_pass() { 0 } else { 1 },
            steps,
            virtual_time_ns: 0,
            event_count: steps,
            event_hash: if steps == 0 {
                String::new()
            } else {
                format!("sha256:{id}")
            },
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
        }
    }

    #[test]
    fn check_output_and_next_pointers_handle_harness_errors_safely() {
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::FailureInfo;

        let mut h_rec = make_test_record("harn0001", 0, RunStatus::HarnessError, 0);
        h_rec.failure = Some(FailureInfo {
            kind: "harness_error".to_string(),
            message: "worker crashed on startup".to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });

        let outcome = CheckOutcome {
            batch: CheckBatchResult {
                records: vec![h_rec.clone()],
                retained_passing: Vec::new(),
                failed_runs: Vec::new(),
            },
            harness_error_runs: vec![h_rec.clone()],
            outcome_breakdown: OutcomeBreakdown {
                harness_error: 1,
                ..OutcomeBreakdown::default()
            },
            distinct_schedules: 0,
            zero_step_runs: 1,
            confidence_bound_95: None,
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: None,
            exhaustive: None,
            guided: None,
            clustering: None,
            why_no_repro: None,
            target: "tests/test_app.py::test_fn".to_string(),
        };

        let next = build_check_next_pointers(&outcome, None);
        assert_eq!(
            next,
            vec![
                "rewind ls --status harness_error",
                "rewind triage -- tests/test_app.py::test_fn",
            ]
        );
        for forbidden in ["rewind prove", "rewind where", "rewind confirm", "rewind cluster"] {
            assert!(!next.iter().any(|p| p.contains(forbidden)));
        }

        let mut txt_buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Python, &next, false, &mut txt_buf)
            .unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(txt.contains("0 passed, 0 failed, 1 harness errors (agent/worker failed before test ran; not a test bug)"));
        assert!(txt.contains("harness error [harness_error] (run harn0001): worker crashed on startup"));

        let mut json_buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Python, &next, true, &mut json_buf)
            .unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["harnessErrors"], 1);
        assert_eq!(val["zeroStepRuns"], 1);
        assert_eq!(val["harnessErrorRuns"].as_array().unwrap().len(), 1);

        let ls_next = build_ls_next_pointers(&[h_rec], "");
        assert_eq!(
            ls_next,
            vec![
                "rewind triage --run-id harn0001",
                "rewind ls --status harness_error",
            ]
        );
    }

    #[test]
    fn check_output_handles_zero_steps_ci_bound_unmanaged_and_bisect_order_next() {
        use rewind_core::analysis::AnalysisResult;
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::FailureInfo;

        // 1) Zero-step passing runs (distinct == 0, zero_step_runs > 0)
        let z_rec = make_test_record("zero0001", 0, RunStatus::Pass, 0);
        let z_outcome = CheckOutcome {
            batch: CheckBatchResult {
                records: vec![z_rec],
                retained_passing: Vec::new(),
                failed_runs: Vec::new(),
            },
            harness_error_runs: Vec::new(),
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 1,
                ..OutcomeBreakdown::default()
            },
            distinct_schedules: 0,
            zero_step_runs: 1,
            confidence_bound_95: None,
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: None,
            exhaustive: None,
            guided: None,
            clustering: None,
            why_no_repro: None,
            target: "tests/test_app.py::test_fn".to_string(),
        };
        let z_next = build_check_next_pointers(&z_outcome, None);
        assert_eq!(
            z_next,
            vec!["rewind triage -- tests/test_app.py::test_fn", "rewind ls"]
        );
        let mut z_txt = Vec::new();
        write_unified_check_output(&z_outcome, RuntimeKind::Python, &z_next, false, &mut z_txt)
            .unwrap();
        let z_str = String::from_utf8(z_txt).unwrap();
        assert!(z_str.contains("0 distinct schedules explored (0 scheduling steps recorded"));

        let mut z_json = Vec::new();
        write_unified_check_output(&z_outcome, RuntimeKind::Python, &z_next, true, &mut z_json)
            .unwrap();
        let z_val: Value = serde_json::from_slice(&z_json).unwrap();
        assert_eq!(z_val["distinctSchedules"], 0);
        assert_eq!(z_val["zeroStepRuns"], 1);

        // 2) Clean passing runs with distinct > 0 and 95% CI bound + unmanaged threads warning
        let mut p_rec = make_test_record("pass0001", 0, RunStatus::Pass, 10);
        p_rec.unmanaged_threads_observed = Some(2);
        p_rec.unmanaged_thread_names = Some(vec!["native-pool-1".to_string()]);
        let ci_outcome = CheckOutcome {
            batch: CheckBatchResult {
                records: vec![p_rec],
                retained_passing: Vec::new(),
                failed_runs: Vec::new(),
            },
            harness_error_runs: Vec::new(),
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 1,
                ..OutcomeBreakdown::default()
            },
            distinct_schedules: 5,
            zero_step_runs: 0,
            confidence_bound_95: Some(0.058),
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 2,
            unmanaged_thread_names: vec!["native-pool-1".to_string()],
            analysis: None,
            exhaustive: None,
            guided: None,
            clustering: None,
            why_no_repro: None,
            target: "tests/test_app.py::test_fn".to_string(),
        };
        let ci_next = build_check_next_pointers(&ci_outcome, None);
        let mut ci_txt = Vec::new();
        write_unified_check_output(&ci_outcome, RuntimeKind::Python, &ci_next, false, &mut ci_txt)
            .unwrap();
        let ci_str = String::from_utf8(ci_txt).unwrap();
        assert!(ci_str.contains("(95% CI: failure rate < 5.8%)"));
        assert!(ci_str.contains("warning: unmanaged threads observed outside scheduler boundary (count=2, threads=[native-pool-1])"));

        // 3) Failed run with state_leak / static_mutation -> next: rewind bisect-order,
        //    plus replayed_prior_failures, confidence_warning, and recommended_verify_seeds
        let mut leak_rec = make_test_record("leak0001", 7, RunStatus::Fail, 12);
        leak_rec.perturbations.check_state_leak = true;
        leak_rec.failure = Some(FailureInfo {
            kind: "state_leak".to_string(),
            message: "static mutation detected across tests".to_string(),
            step: Some(8),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let leak_outcome = CheckOutcome {
            batch: CheckBatchResult {
                records: vec![leak_rec.clone()],
                retained_passing: Vec::new(),
                failed_runs: vec![leak_rec],
            },
            harness_error_runs: Vec::new(),
            outcome_breakdown: OutcomeBreakdown {
                target_failure: 1,
                ..OutcomeBreakdown::default()
            },
            distinct_schedules: 1,
            zero_step_runs: 0,
            confidence_bound_95: None,
            recommended_verify_seeds: Some(299),
            replayed_prior_failures: 1,
            replayed_prior_seeds: vec![7],
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: Some(AnalysisResult {
                failing_run_id: "leak0001".to_string(),
                deciding_step: Some(0),
                deciding_range: None,
                deciding_event: None,
                passing_fork_run_id: None,
                passing_fork_step: None,
                first_divergence: None,
                samples_executed: 24,
                confidence_warning: Some("24/24 forks at step 0 failed".to_string()),
            }),
            exhaustive: None,
            guided: None,
            clustering: None,
            why_no_repro: None,
            target: "tests/test_app.py::test_fn".to_string(),
        };
        let leak_next = build_check_next_pointers(&leak_outcome, None);
        assert!(leak_next
            .iter()
            .any(|p| p.starts_with("rewind bisect-order") && p.contains("-- tests/test_app.py::test_fn")));

        let mut leak_txt = Vec::new();
        write_unified_check_output(
            &leak_outcome,
            RuntimeKind::Python,
            &leak_next,
            false,
            &mut leak_txt,
        )
        .unwrap();
        let leak_str = String::from_utf8(leak_txt).unwrap();
        assert!(leak_str.contains("re-ran 1 previously failing (seed, strategy) pair(s) first (seeds: 7)"));
        assert!(leak_str.contains("warning: 24/24 forks at step 0 failed"));
        assert!(leak_str.contains("recommended verify seeds (95% CI): 299"));
    }

    #[test]
    fn unified_check_output_surfaces_outcome_breakdown_why_no_repro_and_next_pointers() {
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::FailureInfo;
        use rewind_core::store::RunStore;
        use rewind_core::why_no_repro::build_why_no_repro_from_batch;

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        let mut p1 = make_test_record("pass_ok", 0, RunStatus::Pass, 5);
        p1.target_reached = Some(true);
        let mut tnr = make_test_record("tnr_0001", 1, RunStatus::Pass, 0);
        tnr.target_reached = Some(false);
        let mut env_f = make_test_record("env_0001", 2, RunStatus::Fail, 2);
        env_f.failure = Some(FailureInfo {
            kind: "bind_collision".to_string(),
            message: "Address already in use".to_string(),
            step: None,
            thread: None,
            location: None,
            deadlock: None,
            divergence: None,
        });
        let inst = make_test_record("inst_001", 3, RunStatus::UnmanagedError, 1);

        let records = vec![p1, tnr, env_f, inst];
        let breakdown = OutcomeBreakdown::from_records(&records);
        assert_eq!(breakdown.target_pass, 1);
        assert_eq!(breakdown.target_failure, 0);
        assert_eq!(breakdown.target_not_reached, 1);
        assert_eq!(breakdown.environment_failure, 1);
        assert_eq!(breakdown.instrumentation_abort, 1);
        assert_eq!(breakdown.valid_runs(), 1);

        let why = build_why_no_repro_from_batch(
            &store,
            &records,
            &breakdown,
            "tests/test_app.py::test_fn",
            None,
        );
        let outcome = CheckOutcome {
            batch: CheckBatchResult {
                records,
                retained_passing: Vec::new(),
                failed_runs: Vec::new(),
            },
            harness_error_runs: Vec::new(),
            outcome_breakdown: breakdown,
            distinct_schedules: 1,
            zero_step_runs: 1,
            confidence_bound_95: breakdown.confidence_bound_95(1),
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: None,
            exhaustive: None,
            guided: None,
            clustering: None,
            why_no_repro: Some(why),
            target: "tests/test_app.py::test_fn".to_string(),
        };

        let next = build_check_next_pointers(&outcome, None);
        assert!(next.iter().any(|c| c.starts_with("rewind why-no-repro")));
        assert!(next.iter().any(|c| c.starts_with("rewind triage")));

        let mut txt_buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Python, &next, false, &mut txt_buf)
            .unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(txt.contains("1 instrumentation aborts"), "txt={txt}");
        assert!(txt.contains("1 environment failures"), "txt={txt}");
        assert!(txt.contains("1 target-not-reached runs"), "txt={txt}");
        assert!(txt.contains("control: target_executed="), "txt={txt}");
        assert!(txt.contains("boundaries: external_io="), "txt={txt}");

        let mut json_buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Python, &next, true, &mut json_buf)
            .unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["validRuns"], 1);
        assert_eq!(val["outcomeBreakdown"]["targetPass"], 1);
        assert_eq!(val["outcomeBreakdown"]["targetNotReached"], 1);
        assert_eq!(val["outcomeBreakdown"]["environmentFailure"], 1);
        assert_eq!(val["outcomeBreakdown"]["instrumentationAbort"], 1);
        assert_eq!(val["whyNoRepro"]["diagnostics"].as_array().unwrap().len(), 7);
    }

    #[test]
    fn unified_check_class_not_found_target_prints_hint_and_classpath_next_pointers() {
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::BlockerInfo;
        use rewind_core::store::RunStore;
        use rewind_core::why_no_repro::build_why_no_repro_from_batch;

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let target = "com.example.NopeTest#x";
        let records: Vec<RunRecord> = (0..2)
            .map(|i| {
                let mut r = make_test_record(&format!("cnf_{i:04}"), i, RunStatus::Fail, 0);
                r.runtime = RuntimeKind::Jvm;
                r.target = target.to_string();
                r.target_reached = Some(false);
                r.first_blocker = Some(BlockerInfo {
                    phase: "setup".to_string(),
                    class_name: Some("com.example.NopeTest".to_string()),
                    exception_type: Some("java.lang.ClassNotFoundException".to_string()),
                    message: "com.example.NopeTest".to_string(),
                    stack_top: None,
                });
                r
            })
            .collect();
        let breakdown = OutcomeBreakdown::from_records(&records);
        assert_eq!(breakdown.target_not_reached, 2);
        let why = build_why_no_repro_from_batch(&store, &records, &breakdown, target, None);
        let outcome = CheckOutcome {
            batch: CheckBatchResult {
                records,
                retained_passing: Vec::new(),
                failed_runs: Vec::new(),
            },
            harness_error_runs: Vec::new(),
            outcome_breakdown: breakdown,
            distinct_schedules: 1,
            zero_step_runs: 2,
            confidence_bound_95: None,
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: None,
            exhaustive: None,
            guided: None,
            clustering: None,
            why_no_repro: Some(why),
            target: target.to_string(),
        };

        let next = build_check_next_pointers(&outcome, None);
        assert!(next[0].contains("Compile the test classes"), "{next:?}");
        assert!(next.iter().any(|c| c.contains("--gradle-task :<module>:test")));
        assert!(next.iter().any(|c| c.contains("--cp <classpath> --junit")));
        assert!(next.last().unwrap().starts_with("rewind triage -- "), "{next:?}");
        assert!(!next.iter().any(|c| c.starts_with("rewind why-no-repro") || c.starts_with("rewind ls")));

        let mut txt_buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Jvm, &next, false, &mut txt_buf).unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(
            txt.contains("hint: target class com.example.NopeTest is not on the resolved classpath ("),
            "txt={txt}"
        );
        assert!(!txt.contains("next: rewind why-no-repro"), "txt={txt}");

        let mut json_buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Jvm, &next, true, &mut json_buf).unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        let json_next: Vec<String> = val["next"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(json_next, next);
    }

    #[test]
    fn where_output_renders_connections_and_async_chains_in_text_and_json() {
        use rewind_core::where_state::{AsyncChainSnapshot, NetConnectionSnapshot, ThreadSnapshot};
        use std::collections::BTreeMap;

        let mut connections = BTreeMap::new();
        connections.insert(
            "conn-1".to_string(),
            NetConnectionSnapshot {
                conn_id: "conn-1".to_string(),
                authority: "api.example.com:8443".to_string(),
                logical_port: Some(8443),
                local_port: Some(51234),
                state: "checked_out".to_string(),
                reused: true,
                reuse_count: 2,
                owner_thread: Some("T1".to_string()),
                idle_age_ms: Some(42),
                last_op: "NET_CHECKOUT".to_string(),
                last_loc: "Pool.java:44".to_string(),
                last_step: 5,
            },
        );
        connections.insert(
            "conn-2".to_string(),
            NetConnectionSnapshot {
                conn_id: "conn-2".to_string(),
                authority: String::new(),
                logical_port: None,
                local_port: None,
                state: "idle".to_string(),
                reused: false,
                reuse_count: 0,
                owner_thread: None,
                idle_age_ms: None,
                last_op: "NET_RETURN".to_string(),
                last_loc: String::new(),
                last_step: 6,
            },
        );

        let mut async_chains = BTreeMap::new();
        async_chains.insert(
            "cf#1".to_string(),
            AsyncChainSnapshot {
                chain_id: "cf#1".to_string(),
                stage_op: "thenApplyAsync".to_string(),
                registered_at: Some("Service.java:20".to_string()),
                registered_thread: Some("T0".to_string()),
                registered_step: Some(2),
                completed_at: Some("Service.java:30".to_string()),
                completed_thread: Some("T1".to_string()),
                completed_step: Some(4),
                executed_at: Some("Service.java:40".to_string()),
                executed_thread: Some("T2".to_string()),
                callback_start_step: Some(5),
                callback_end_step: Some(6),
                state: "finished".to_string(),
            },
        );

        let mut threads = BTreeMap::new();
        threads.insert("T1".to_string(), ThreadSnapshot::default());

        let snap = WhereSnapshot {
            run_id: "run0001".to_string(),
            target: "com.example.NetTest#testReuse".to_string(),
            run_status: RunStatus::Fail,
            max_step: 6,
            step: 6,
            active_thread: Some("T1".to_string()),
            virtual_time_ns: 42_000_000,
            event_at_step: None,
            surrounding_events: Vec::new(),
            threads,
            connections,
            async_chains,
            failure: None,
            localization_kind: None,
            blocker_localization: None,
        };
        let next = vec!["rewind replay run0001".to_string()];

        let mut txt_buf = Vec::new();
        emit_where_output(&snap, Path::new("/tmp/store"), &next, false, &mut txt_buf).unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(txt.contains("connections (2):"), "txt={txt}");
        assert!(txt.contains("conn-1: state=checked_out origin=reused (2x) authority=api.example.com:8443 logical_port=8443 local_port=51234 owner=T1 idle_age=42ms op=NET_CHECKOUT loc=Pool.java:44"), "txt={txt}");
        assert!(txt.contains("conn-2: state=idle origin=new authority=<unknown> op=NET_RETURN loc=<unknown>"), "txt={txt}");
        assert!(txt.contains("async chains (1):"), "txt={txt}");
        assert!(txt.contains("cf#1: state=finished stage_op=thenApplyAsync registered=(loc=Service.java:20 thread=T0 step=2) completed=(loc=Service.java:30 thread=T1 step=4) executed=(loc=Service.java:40 thread=T2 step=5..6)"), "txt={txt}");

        let mut json_buf = Vec::new();
        emit_where_output(&snap, Path::new("/tmp/store"), &next, true, &mut json_buf).unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["connections"]["conn-1"]["reused"], true);
        assert_eq!(val["connections"]["conn-1"]["reuseCount"], 2);
        assert_eq!(val["connections"]["conn-1"]["idleAgeMs"], 42);
        assert_eq!(val["async_chains"]["cf#1"]["stageOp"], "thenApplyAsync");
        assert_eq!(val["async_chains"]["cf#1"]["callbackStartStep"], 5);
    }

    #[test]
    fn where_output_caps_completed_async_chains_to_15_most_recent_while_keeping_all_active_and_json() {
        use rewind_core::where_state::{AsyncChainSnapshot, ThreadSnapshot};
        use std::collections::BTreeMap;

        let mut async_chains = BTreeMap::new();
        async_chains.insert(
            "active-reg".to_string(),
            AsyncChainSnapshot {
                chain_id: "active-reg".to_string(),
                stage_op: "thenApplyAsync".to_string(),
                registered_at: Some("App.java:10".to_string()),
                registered_thread: Some("T0".to_string()),
                registered_step: Some(1),
                completed_at: None,
                completed_thread: None,
                completed_step: None,
                executed_at: None,
                executed_thread: None,
                callback_start_step: None,
                callback_end_step: None,
                state: "registered".to_string(),
            },
        );
        async_chains.insert(
            "active-run".to_string(),
            AsyncChainSnapshot {
                chain_id: "active-run".to_string(),
                stage_op: "thenComposeAsync".to_string(),
                registered_at: Some("App.java:12".to_string()),
                registered_thread: Some("T0".to_string()),
                registered_step: Some(2),
                completed_at: Some("App.java:15".to_string()),
                completed_thread: Some("T1".to_string()),
                completed_step: Some(3),
                executed_at: Some("App.java:20".to_string()),
                executed_thread: Some("T2".to_string()),
                callback_start_step: Some(4),
                callback_end_step: None,
                state: "running".to_string(),
            },
        );

        for idx in 1..=20u64 {
            let id = format!("done-{idx:02}");
            let state = if idx % 2 == 0 { "finished" } else { "completed" };
            async_chains.insert(
                id.clone(),
                AsyncChainSnapshot {
                    chain_id: id,
                    stage_op: "thenRunAsync".to_string(),
                    registered_at: Some("App.java:30".to_string()),
                    registered_thread: Some("T0".to_string()),
                    registered_step: Some(idx * 10),
                    completed_at: Some("App.java:35".to_string()),
                    completed_thread: Some("T1".to_string()),
                    completed_step: Some(idx * 10 + 1),
                    executed_at: (state == "finished").then(|| "App.java:40".to_string()),
                    executed_thread: (state == "finished").then(|| "T2".to_string()),
                    callback_start_step: (state == "finished").then_some(idx * 10 + 2),
                    callback_end_step: (state == "finished").then_some(idx * 10 + 3),
                    state: state.to_string(),
                },
            );
        }

        let mut threads = BTreeMap::new();
        threads.insert("T0".to_string(), ThreadSnapshot::default());
        let snap = WhereSnapshot {
            run_id: "run_async_cap".to_string(),
            target: "com.example.AsyncTest#testMany".to_string(),
            run_status: RunStatus::Fail,
            max_step: 250,
            step: 250,
            active_thread: Some("T0".to_string()),
            virtual_time_ns: 1000,
            event_at_step: None,
            surrounding_events: Vec::new(),
            threads,
            connections: BTreeMap::new(),
            async_chains,
            failure: None,
            localization_kind: None,
            blocker_localization: None,
        };

        let mut txt_buf = Vec::new();
        emit_where_output(&snap, Path::new("/tmp/store"), &[], false, &mut txt_buf).unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();

        assert!(txt.contains("async chains (22):"), "txt={txt}");
        assert!(txt.contains("active-reg:"), "txt={txt}");
        assert!(txt.contains("active-run:"), "txt={txt}");
        for idx in 1..=5 {
            assert!(
                !txt.contains(&format!("done-{idx:02}:")),
                "oldest completed chain done-{idx:02} should be truncated:\n{txt}"
            );
        }
        for idx in 6..=20 {
            assert!(
                txt.contains(&format!("done-{idx:02}:")),
                "recent completed chain done-{idx:02} should be present:\n{txt}"
            );
        }
        assert!(
            txt.contains("  ... and 5 more completed async chain(s)"),
            "expected truncation summary line:\n{txt}"
        );

        let mut json_buf = Vec::new();
        emit_where_output(&snap, Path::new("/tmp/store"), &[], true, &mut json_buf).unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["async_chains"].as_object().unwrap().len(), 22);
    }

    #[test]
    fn load_expected_signature_merges_inline_exprs_and_file() {
        let dir = tempdir().unwrap();
        let sig_path = dir.path().join("sig.txt");
        std::fs::write(
            &sig_path,
            "# comment\nstack:Pool.borrow\nexception:java.lang.IllegalStateException\n",
        )
        .unwrap();

        assert_eq!(load_expected_signature(&[], None).unwrap(), None);

        let sig = load_expected_signature(
            &[
                "assert:expected 42".to_string(),
                "rpc_status:UNAVAILABLE".to_string(),
            ],
            Some(&sig_path),
        )
        .unwrap()
        .expect("expected non-empty signature");

        assert_eq!(sig.assertion_contains, vec!["expected 42"]);
        assert_eq!(sig.stack_contains, vec!["Pool.borrow"]);
        assert_eq!(
            sig.exception_type.as_deref(),
            Some("java.lang.IllegalStateException")
        );
        assert_eq!(sig.rpc_status.as_deref(), Some("UNAVAILABLE"));
    }

    #[test]
    fn emit_where_output_renders_setup_blocker_localization_in_human_and_json() {
        use rewind_core::schema::BlockerInfo;
        use std::collections::BTreeMap;

        let snap = WhereSnapshot {
            run_id: "blk0001".to_string(),
            target: "com.example.AppTest#testInit".to_string(),
            run_status: RunStatus::Fail,
            max_step: 0,
            step: 0,
            active_thread: Some("T0".to_string()),
            virtual_time_ns: 0,
            event_at_step: Some(CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::Step,
                op: "TARGET_START".to_string(),
                loc: "AppTest.java:10".to_string(),
                res: String::new(),
                detail: String::new(),
            }),
            surrounding_events: Vec::new(),
            threads: BTreeMap::new(),
            connections: BTreeMap::new(),
            async_chains: BTreeMap::new(),
            failure: None,
            localization_kind: Some("setup_blocker".to_string()),
            blocker_localization: Some(BlockerInfo {
                phase: "before_each".to_string(),
                class_name: Some("com.example.AppTest".to_string()),
                exception_type: Some("java.net.BindException".to_string()),
                message: "Address already in use".to_string(),
                stack_top: Some("com.example.AppTest.setUp(AppTest.java:22)".to_string()),
            }),
        };

        let mut txt_buf = Vec::new();
        emit_where_output(&snap, Path::new("/tmp/store"), &[], false, &mut txt_buf).unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(
            txt.contains("localization: setup_blocker (phase=before_each, class=com.example.AppTest, exception=java.net.BindException)"),
            "txt={txt}"
        );
        assert!(txt.contains("blocker: Address already in use"), "txt={txt}");
        assert!(
            txt.contains("stack_top: com.example.AppTest.setUp(AppTest.java:22)"),
            "txt={txt}"
        );
        assert!(!txt.contains("at step 0:"), "should suppress step 0 TARGET_START:\n{txt}");

        let mut json_buf = Vec::new();
        emit_where_output(&snap, Path::new("/tmp/store"), &[], true, &mut json_buf).unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["localization_kind"], "setup_blocker");
        assert_eq!(val["blocker_localization"]["phase"], "before_each");
        assert_eq!(
            val["blocker_localization"]["className"],
            "com.example.AppTest"
        );
        assert_eq!(
            val["blocker_localization"]["exceptionType"],
            "java.net.BindException"
        );
        assert_eq!(
            val["blocker_localization"]["message"],
            "Address already in use"
        );
        assert_eq!(
            val["blocker_localization"]["stackTop"],
            "com.example.AppTest.setUp(AppTest.java:22)"
        );
    }

    #[test]
    fn unified_check_args_and_output_track_signature_and_perturbation_counts() {
        use clap::Parser;
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::{FailureInfo, PerturbationConfig};

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: UnifiedCheckArgs,
        }

        let parsed = Wrap::try_parse_from([
            "check",
            "--expected-signature",
            "assert:race boom",
            "--signature-file",
            "sig.json",
            "--",
            "tests/test_ex.py::test_a",
        ])
        .unwrap();
        assert_eq!(parsed.args.expected_signature, vec!["assert:race boom"]);
        assert_eq!(parsed.args.signature_file, Some(PathBuf::from("sig.json")));

        let sig = ExpectedSignature::from_exprs(&["assert:race boom".to_string()]);
        let mut orig_fail = make_test_record("fail_orig", 0, RunStatus::Fail, 10);
        orig_fail.failure = Some(FailureInfo {
            kind: "assertion_error".to_string(),
            message: "race boom".to_string(),
            step: Some(8),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        tag_perturbation_and_signature(&mut orig_fail, Some(&sig), None);

        let mut synth_fail = make_test_record("fail_synth", 1, RunStatus::Timeout, 10);
        synth_fail.perturbations = PerturbationConfig {
            timeout_chaos: true,
            ..PerturbationConfig::default()
        };
        synth_fail.failure = Some(FailureInfo {
            kind: "timeout".to_string(),
            message: "synthetic timeout".to_string(),
            step: Some(9),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        tag_perturbation_and_signature(&mut synth_fail, Some(&sig), None);

        let outcome = CheckOutcome {
            batch: CheckBatchResult {
                records: vec![orig_fail.clone(), synth_fail.clone()],
                retained_passing: Vec::new(),
                failed_runs: vec![orig_fail, synth_fail],
            },
            harness_error_runs: Vec::new(),
            outcome_breakdown: OutcomeBreakdown {
                target_failure: 2,
                ..OutcomeBreakdown::default()
            },
            distinct_schedules: 2,
            zero_step_runs: 0,
            confidence_bound_95: None,
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: None,
            exhaustive: None,
            guided: None,
            clustering: None,
            why_no_repro: None,
            target: "tests/test_ex.py::test_a".to_string(),
        };

        let mut txt_buf = Vec::new();
        write_unified_check_output_with_signature(
            &outcome,
            RuntimeKind::Python,
            &[],
            Some(&sig),
            false,
            &mut txt_buf,
        )
        .unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(txt.contains("signature: matched=1 unmatched_failures=1"), "txt={txt}");
        assert!(
            txt.contains("perturbation: synthetic_failures=1 original_race_failures=1"),
            "txt={txt}"
        );

        let mut json_buf = Vec::new();
        write_unified_check_output_with_signature(
            &outcome,
            RuntimeKind::Python,
            &[],
            Some(&sig),
            true,
            &mut json_buf,
        )
        .unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["signatureMatchedRuns"], 1);
        assert_eq!(val["unmatchedFailures"], 1);
        assert_eq!(val["perturbationInducedFailures"], 1);
        assert_eq!(val["originalRaceFailures"], 1);
    }

    fn signature_batch_outcome(
        runs: Vec<RunRecord>,
        analysis: Option<rewind_core::analysis::AnalysisResult>,
    ) -> CheckOutcome {
        use rewind_core::runner::CheckBatchResult;
        let failed_runs: Vec<RunRecord> =
            runs.iter().filter(|r| !r.status.is_pass()).cloned().collect();
        let harness_error_runs: Vec<RunRecord> = runs
            .iter()
            .filter(|r| classify_outcome(r) == OutcomeClass::HarnessError)
            .cloned()
            .collect();
        CheckOutcome {
            outcome_breakdown: OutcomeBreakdown::from_records(&runs),
            batch: CheckBatchResult {
                records: runs,
                retained_passing: Vec::new(),
                failed_runs,
            },
            harness_error_runs,
            distinct_schedules: 2,
            zero_step_runs: 0,
            confidence_bound_95: None,
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis,
            exhaustive: None,
            guided: None,
            clustering: None,
            why_no_repro: None,
            target: "tests/test_ex.py::test_a".to_string(),
        }
    }

    fn signature_batch_runs(sig: &ExpectedSignature, with_match: bool) -> Vec<RunRecord> {
        use rewind_core::schema::FailureInfo;
        let failure = |kind: &str, message: &str, step: u64| FailureInfo {
            kind: kind.to_string(),
            message: message.to_string(),
            step: Some(step),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        };
        let mut harness = make_test_record("he_01", 0, RunStatus::HarnessError, 0);
        harness.failure = Some(failure("harness_error", "worker died before the test ran", 0));
        let mut other = make_test_record("fail_other", 1, RunStatus::Fail, 10);
        other.failure = Some(failure("assertion_error", "unrelated null value", 4));
        let mut runs = vec![harness, other];
        if with_match {
            let mut matching = make_test_record("fail_match", 2, RunStatus::Fail, 12);
            matching.failure = Some(failure("assertion_error", "race boom", 9));
            runs.push(matching);
        }
        for rec in &mut runs {
            tag_perturbation_and_signature(rec, Some(sig), None);
        }
        runs
    }

    fn render_check(outcome: &CheckOutcome, sig: &ExpectedSignature, json: bool) -> String {
        let mut buf = Vec::new();
        write_unified_check_output_with_signature(
            outcome,
            RuntimeKind::Python,
            &[],
            Some(sig),
            json,
            &mut buf,
        )
        .unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn check_signature_first_failure_is_the_matching_run_and_harness_errors_are_not_unmatched() {
        let sig = ExpectedSignature::from_exprs(&["assert:race boom".to_string()]);
        let runs = signature_batch_runs(&sig, true);
        assert_eq!(classify_outcome(&runs[0]), OutcomeClass::HarnessError);
        assert_eq!(runs[0].signature_matched, Some(false));
        let analysis = rewind_core::analysis::AnalysisResult {
            failing_run_id: "fail_match".to_string(),
            deciding_step: Some(7),
            deciding_range: None,
            deciding_event: None,
            passing_fork_run_id: None,
            passing_fork_step: None,
            first_divergence: None,
            samples_executed: 4,
            confidence_warning: None,
        };
        let outcome = signature_batch_outcome(runs, Some(analysis));

        let val: Value = serde_json::from_str(&render_check(&outcome, &sig, true)).unwrap();
        assert_eq!(val["signatureMatchedRuns"], 1);
        assert_eq!(val["unmatchedFailures"], 1, "harness error must not count: {val}");
        assert_eq!(val["firstFailure"]["runId"], "fail_match");
        assert_eq!(val["firstUnmatchedFailure"]["runId"], "fail_other");
        assert!(val.get("signatureNote").is_none());

        let txt = render_check(&outcome, &sig, false);
        assert!(txt.contains("(first failure: seed 2, run fail_match)"), "txt={txt}");
        assert!(txt.contains("step 7 decides it"), "txt={txt}");
        assert!(txt.contains("signature: matched=1 unmatched_failures=1"), "txt={txt}");

        let next = build_check_next_pointers(&outcome, None);
        assert_eq!(next[0], "rewind where fail_match --step 7");
        assert!(!next.iter().any(|c| c.contains("fail_other")), "{next:?}");
    }

    #[test]
    fn check_signature_without_a_matching_failure_never_presents_another_failure_as_expected() {
        let sig = ExpectedSignature::from_exprs(&["assert:race boom".to_string()]);
        let outcome = signature_batch_outcome(signature_batch_runs(&sig, false), None);

        let val: Value = serde_json::from_str(&render_check(&outcome, &sig, true)).unwrap();
        assert_eq!(val["signatureMatchedRuns"], 0);
        assert_eq!(val["unmatchedFailures"], 1);
        assert!(val["firstFailure"].is_null(), "{val}");
        assert_eq!(val["firstUnmatchedFailure"]["runId"], "fail_other");
        assert!(val["signatureNote"]
            .as_str()
            .is_some_and(|n| n.contains("not the expected one")));

        let txt = render_check(&outcome, &sig, false);
        assert!(!txt.contains("(first failure:"), "txt={txt}");
        assert!(
            txt.contains("first other failure, not the expected one: seed 1, run fail_other"),
            "txt={txt}"
        );
        assert!(txt.contains("signature: matched=0 unmatched_failures=1"), "txt={txt}");

        let next = build_check_next_pointers(&outcome, None);
        assert!(next[0].starts_with("rewind why-no-repro --target"), "{next:?}");
        assert_eq!(next.last().unwrap(), "rewind where fail_other --step 4");
    }

    #[test]
    fn check_output_surfaces_fault_telemetry_and_missing_prerequisites_when_failed_gt_zero() {
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::FailureInfo;

        let mut rec1 = make_test_record("fail_ft1", 0, RunStatus::Fail, 10);
        rec1.failure = Some(FailureInfo {
            kind: "java.net.UnknownHostException".to_string(),
            message: "consul.internal:8500: Name or service not known".to_string(),
            step: Some(4),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        rec1.fault_telemetry = Some(FaultTelemetry {
            configured: true,
            rule_count: 2,
            target_call_reached: false,
            target_call_count: 0,
            fault_matched: false,
            fault_match_count: 0,
            fault_injected: false,
            fault_inject_count: 0,
            matched_rules: vec![],
            observed_calls: vec!["GET http://consul.internal:8500/v1/agent/self".to_string()],
        });

        let mut rec2 = make_test_record("fail_ft2", 1, RunStatus::Fail, 12);
        rec2.failure = Some(FailureInfo {
            kind: "RuntimeException".to_string(),
            message: "Kafka broker localhost:9092 not available".to_string(),
            step: Some(6),
            thread: Some("T1".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        rec2.fault_telemetry = Some(FaultTelemetry {
            configured: true,
            rule_count: 3,
            target_call_reached: true,
            target_call_count: 4,
            fault_matched: true,
            fault_match_count: 2,
            fault_injected: true,
            fault_inject_count: 1,
            matched_rules: vec!["http-orders-503".to_string()],
            observed_calls: vec![
                "GET http://consul.internal:8500/v1/agent/self".to_string(),
                "POST http://orders.internal/v1/charge".to_string(),
            ],
        });

        let outcome = CheckOutcome {
            batch: CheckBatchResult {
                records: vec![rec1.clone(), rec2.clone()],
                retained_passing: Vec::new(),
                failed_runs: vec![rec1, rec2],
            },
            harness_error_runs: Vec::new(),
            outcome_breakdown: OutcomeBreakdown {
                target_failure: 2,
                ..OutcomeBreakdown::default()
            },
            distinct_schedules: 2,
            zero_step_runs: 0,
            confidence_bound_95: None,
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: None,
            exhaustive: None,
            guided: None,
            clustering: None,
            why_no_repro: None,
            target: "com.example.OrderClientTest#testRetry".to_string(),
        };

        let mut txt_buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Jvm, &[], false, &mut txt_buf).unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(
            txt.contains("fault_telemetry: configured=true rules=3 target_call_reached=true (4) fault_matched=true (2) fault_injected=true (1)"),
            "txt={txt}"
        );
        assert!(txt.contains("matched_rules: http-orders-503"), "txt={txt}");
        assert!(
            txt.contains("observed_calls: GET http://consul.internal:8500/v1/agent/self, POST http://orders.internal/v1/charge"),
            "txt={txt}"
        );
        assert!(txt.contains("missing_prerequisites: 2"), "txt={txt}");
        assert!(txt.contains("kind=service_discovery"), "txt={txt}");
        assert!(txt.contains("kind=message_broker"), "txt={txt}");

        let mut json_buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Jvm, &[], true, &mut json_buf).unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["failed"], 2);
        assert_eq!(val["faultTelemetry"]["configured"], true);
        assert_eq!(val["faultTelemetry"]["ruleCount"], 3);
        assert_eq!(val["faultTelemetry"]["targetCallReached"], true);
        assert_eq!(val["faultTelemetry"]["targetCallCount"], 4);
        assert_eq!(val["faultTelemetry"]["faultMatched"], true);
        assert_eq!(val["faultTelemetry"]["faultMatchCount"], 2);
        assert_eq!(val["faultTelemetry"]["faultInjected"], true);
        assert_eq!(val["faultTelemetry"]["faultInjectCount"], 1);
        assert_eq!(
            val["faultTelemetry"]["matchedRules"],
            json!(["http-orders-503"])
        );
        assert_eq!(
            val["faultTelemetry"]["observedCalls"].as_array().unwrap().len(),
            2
        );
        let prereqs = val["missingPrerequisites"].as_array().unwrap();
        assert_eq!(prereqs.len(), 2);
    }

    #[test]
    fn apply_signature_and_refresh_clustering_updates_cluster_signature_counts() {
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::FailureInfo;

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let mut match_rec = make_test_record("cl_match", 0, RunStatus::Fail, 10);
        match_rec.failure = Some(FailureInfo {
            kind: "assertion_error".to_string(),
            message: "expected 42 but got 0".to_string(),
            step: Some(8),
            thread: Some("T1".to_string()),
            location: Some(rewind_core::schema::LocationInfo {
                file: "Counter.java".to_string(),
                line: Some(15),
                function: None,
            }),
            deadlock: None,
            divergence: None,
        });
        let (_id1, d1) = store.allocate_run_dir("cl_match").unwrap();
        store.write_run_record(&d1, &match_rec).unwrap();
        std::fs::write(d1.join("events.jsonl"), "").unwrap();

        let mut other_rec = make_test_record("cl_other", 1, RunStatus::Fail, 10);
        other_rec.failure = Some(FailureInfo {
            kind: "java.lang.NullPointerException".to_string(),
            message: "null pointer in cleanup".to_string(),
            step: Some(5),
            thread: Some("T0".to_string()),
            location: Some(rewind_core::schema::LocationInfo {
                file: "Cleanup.java".to_string(),
                line: Some(9),
                function: None,
            }),
            deadlock: None,
            divergence: None,
        });
        let (_id2, d2) = store.allocate_run_dir("cl_other").unwrap();
        store.write_run_record(&d2, &other_rec).unwrap();
        std::fs::write(d2.join("events.jsonl"), "").unwrap();

        let initial_records = vec![match_rec.clone(), other_rec.clone()];
        let initial_cluster = cluster_runs(&store, &initial_records, &BTreeMap::new()).unwrap();
        assert_eq!(initial_cluster.signature_matched_runs, 0);
        assert_eq!(initial_cluster.unmatched_failures, 0);

        let mut outcome = CheckOutcome {
            batch: CheckBatchResult {
                records: initial_records,
                retained_passing: Vec::new(),
                failed_runs: vec![match_rec, other_rec],
            },
            harness_error_runs: Vec::new(),
            outcome_breakdown: OutcomeBreakdown {
                target_failure: 2,
                ..OutcomeBreakdown::default()
            },
            distinct_schedules: 2,
            zero_step_runs: 0,
            confidence_bound_95: None,
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: None,
            exhaustive: None,
            guided: None,
            clustering: Some(initial_cluster),
            why_no_repro: None,
            target: "com.example.CounterTest#testInc".to_string(),
        };

        let sig = ExpectedSignature::from_exprs(&["assert:expected 42".to_string()]);
        apply_signature_and_refresh_clustering(&mut outcome, &store, Some(&sig)).unwrap();

        let refreshed = outcome.clustering.as_ref().expect("refreshed clustering");
        assert_eq!(refreshed.signature_matched_runs, 1);
        assert_eq!(refreshed.unmatched_failures, 1);
        assert!(refreshed
            .clusters
            .iter()
            .any(|c| c.run_ids.contains(&"cl_match".to_string())
                && c.signature_matched == Some(true)));
        assert!(refreshed
            .clusters
            .iter()
            .any(|c| c.run_ids.contains(&"cl_other".to_string())
                && c.signature_matched == Some(false)));
    }

    #[test]
    fn unified_check_parses_gradle_task_and_infers_jvm_even_with_pyproject() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: UnifiedCheckArgs,
        }

        let parsed = Wrap::try_parse_from([
            "check",
            "--gradle-task",
            ":app:integrationTest",
            "--",
            "CustomTarget",
        ])
        .unwrap();
        assert_eq!(
            parsed.args.jvm.gradle_task.as_deref(),
            Some(":app:integrationTest")
        );

        let py_dir = tempdir().unwrap();
        std::fs::write(py_dir.path().join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        assert_eq!(
            infer_check_runtime(
                parsed.args.runtime,
                &parsed.args.check.target,
                &parsed.args.jvm,
                &PythonCliExtra::default(),
                py_dir.path(),
            ),
            RuntimeKind::Jvm
        );
    }

    #[test]
    fn write_unified_check_output_caps_runs_and_strips_command() {
        use rewind_core::exhaustive::ExhaustiveReport;
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::FailureInfo;

        let make_rec_with_cmd = |id: &str, seed: u64, status: RunStatus| {
            let mut rec = make_test_record(id, seed, status, 5);
            rec.command = vec![
                "java".to_string(),
                "-Dapi.secret=supersecret".to_string(),
                "-cp".to_string(),
                "app.jar".to_string(),
            ];
            if !status.is_pass() && status != RunStatus::HarnessError {
                rec.failure = Some(FailureInfo {
                    kind: "assertion".to_string(),
                    message: "boom".to_string(),
                    step: Some(4),
                    thread: Some("T0".to_string()),
                    location: None,
                    deadlock: None,
                    divergence: None,
                });
            }
            rec
        };

        let retained_passing: Vec<RunRecord> = (0..25u64)
            .map(|i| make_rec_with_cmd(&format!("pass_{i:02}"), i, RunStatus::Pass))
            .collect();
        let failed_runs: Vec<RunRecord> = (0..25u64)
            .map(|i| make_rec_with_cmd(&format!("fail_{i:02}"), 100 + i, RunStatus::Fail))
            .collect();
        let harness_error_runs: Vec<RunRecord> = (0..25u64)
            .map(|i| make_rec_with_cmd(&format!("herr_{i:02}"), 200 + i, RunStatus::HarnessError))
            .collect();
        let mut all_records = Vec::new();
        all_records.extend(retained_passing.iter().cloned());
        all_records.extend(failed_runs.iter().cloned());
        all_records.extend(harness_error_runs.iter().cloned());

        let ex_report = ExhaustiveReport {
            max_preemptions: 1,
            max_runs: 256,
            explored: 75,
            pruned_equivalent: 0,
            pruned_equivalent_schedules: 0,
            pruned_preemption_bound: 0,
            exhaustive_proven: false,
            budget_exhausted: false,
            passed: 25,
            failed: 25,
            outcome_breakdown: OutcomeBreakdown::from_records(&all_records),
            records: all_records.clone(),
            retained_passing: retained_passing.clone(),
            failed_runs: failed_runs.clone(),
            coverage_gaps: vec![],
        };

        let outcome = CheckOutcome {
            batch: CheckBatchResult {
                records: all_records,
                retained_passing,
                failed_runs,
            },
            harness_error_runs,
            outcome_breakdown: OutcomeBreakdown {
                target_pass: 25,
                target_failure: 25,
                harness_error: 25,
                ..OutcomeBreakdown::default()
            },
            distinct_schedules: 50,
            zero_step_runs: 25,
            confidence_bound_95: None,
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: None,
            exhaustive: Some(ex_report),
            guided: None,
            clustering: None,
            why_no_repro: None,
            target: "com.example.AppTest#testRace".to_string(),
        };

        let mut buf = Vec::new();
        write_unified_check_output(&outcome, RuntimeKind::Jvm, &[], true, &mut buf).unwrap();
        let val: Value = serde_json::from_slice(&buf).unwrap();

        assert!(val["firstFailure"].get("command").is_none());
        assert_eq!(
            val["retainedPassing"].as_array().unwrap().len(),
            CHECK_JSON_MAX_RUNS
        );
        assert_eq!(val["retainedPassingTotal"], 25);
        assert_eq!(val["retainedPassingTruncated"], true);
        for item in val["retainedPassing"].as_array().unwrap() {
            assert!(item.get("command").is_none());
        }
        assert_eq!(
            val["failedRuns"].as_array().unwrap().len(),
            CHECK_JSON_MAX_RUNS
        );
        assert_eq!(val["failedRunsTotal"], 25);
        assert_eq!(val["failedRunsTruncated"], true);
        for item in val["failedRuns"].as_array().unwrap() {
            assert!(item.get("command").is_none());
        }
        assert_eq!(
            val["harnessErrorRuns"].as_array().unwrap().len(),
            CHECK_JSON_MAX_RUNS
        );
        assert_eq!(val["harnessErrorRunsTotal"], 25);
        assert_eq!(val["harnessErrorRunsTruncated"], true);
        for item in val["harnessErrorRuns"].as_array().unwrap() {
            assert!(item.get("command").is_none());
        }
        assert_eq!(
            val["exhaustive"]["records"].as_array().unwrap().len(),
            CHECK_JSON_MAX_RUNS
        );
        assert_eq!(val["exhaustive"]["recordsTotal"], 75);
        assert_eq!(val["exhaustive"]["recordsTruncated"], true);
        for item in val["exhaustive"]["records"].as_array().unwrap() {
            assert!(item.get("command").is_none());
        }
    }

    #[test]
    fn check_build_retry_command_scrubs_gradle_arg_secrets() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: CheckBuildArgs,
        }

        let parsed = Wrap::try_parse_from([
            "check-build",
            "--seeds",
            "5",
            "--gradle-arg=-PapiSecret=xyz",
            "--gradle-arg=-Ddb.password=pw",
            "--gradle-arg=--info",
            "--",
            "build",
        ])
        .unwrap();
        let cmd = check_build_retry_command(&parsed.args, 20, None);
        assert!(!cmd.contains("xyz"), "secret leaked in {cmd}");
        assert!(!cmd.contains("=pw"), "password leaked in {cmd}");
        assert!(cmd.contains("[REDACTED]"), "expected redaction in {cmd}");
        assert!(cmd.contains("--gradle-arg=--info"), "non-secret arg dropped in {cmd}");
    }

    #[test]
    fn finish_replay_emits_inputs_drift_and_strips_command() {
        use rewind_cli_common::commands::InputsDrift;

        let mut rec = make_test_record("rep_001", 3, RunStatus::Pass, 5);
        rec.command = vec!["python".to_string(), "-c".to_string(), "secret".to_string()];
        let outcome = ReplayOutcome {
            parent_run_id: "par_001".to_string(),
            parent_failure_step: None,
            parent_replayable: Some(true),
            run: rec,
            identical: true,
            store_dir: PathBuf::from("/tmp/runs"),
            inputs_drift: Some(InputsDrift {
                parent_inputs_hash: "sha256:parent".to_string(),
                current_inputs_hash: "sha256:current".to_string(),
            }),
        };

        let mut json_buf = Vec::new();
        write_unified_replay_output(&outcome, &[], true, &mut json_buf).unwrap();
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["inputsDrift"]["parentInputsHash"], "sha256:parent");
        assert_eq!(val["inputsDrift"]["currentInputsHash"], "sha256:current");
        assert!(val["run"].get("command").is_none());

        let mut txt_buf = Vec::new();
        write_unified_replay_output(&outcome, &[], false, &mut txt_buf).unwrap();
        let txt = String::from_utf8(txt_buf).unwrap();
        assert!(
            txt.contains("warning: inputsDrift: parent=sha256:parent current=sha256:current"),
            "{txt}"
        );
    }

    #[test]
    fn handle_events_unified_truncates_with_limit() {
        use std::io::Write as _;

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let (run_id, run_dir) = store.allocate_run_dir("uevlimit").unwrap();
        let rec = make_test_record(&run_id, 0, RunStatus::Fail, 12);
        store.write_run_record(&run_dir, &rec).unwrap();

        let mut ev_file = std::fs::File::create(run_dir.join("events.jsonl")).unwrap();
        for step in 0..12u64 {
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

        let args = EventsArgs {
            run_id: run_id.clone(),
            from: None,
            to: None,
            thread: None,
            kind: None,
            limit: Some(5),
            json: true,
            store: Some(store.root().to_path_buf()),
        };
        let mut json_buf = Vec::new();
        assert_eq!(handle_events_unified_to(&args, &mut json_buf).unwrap(), 0);
        let val: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["count"], 5);
        assert_eq!(val["events"].as_array().unwrap().len(), 5);
        assert_eq!(val["totalEvents"], 12);
        assert_eq!(val["truncated"], true);

        let mut human_args = args.clone();
        human_args.json = false;
        let mut human_buf = Vec::new();
        assert_eq!(handle_events_unified_to(&human_args, &mut human_buf).unwrap(), 0);
        let human = String::from_utf8(human_buf).unwrap();
        assert!(
            human.contains("... (5 of 12 events shown; raise --limit or narrow --from/--to)"),
            "{human}"
        );

        let mut untrunc_args = args;
        untrunc_args.limit = Some(20);
        let mut untrunc_buf = Vec::new();
        assert_eq!(handle_events_unified_to(&untrunc_args, &mut untrunc_buf).unwrap(), 0);
        let untrunc_val: Value = serde_json::from_slice(&untrunc_buf).unwrap();
        assert_eq!(untrunc_val["count"], 12);
        assert!(untrunc_val.get("totalEvents").is_none());
        assert!(untrunc_val.get("truncated").is_none());
    }

    #[test]
    fn build_check_next_pointers_uses_deciding_step_never_run_end_step() {
        use rewind_core::analysis::AnalysisResult;
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::FailureInfo;

        let mut fail_rec = make_test_record("fail0001", 0, RunStatus::Fail, 250);
        fail_rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "boom".to_string(),
            step: Some(249),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });

        let make_outcome = |analysis: AnalysisResult| CheckOutcome {
            batch: CheckBatchResult {
                records: vec![fail_rec.clone()],
                retained_passing: Vec::new(),
                failed_runs: vec![fail_rec.clone()],
            },
            harness_error_runs: Vec::new(),
            outcome_breakdown: OutcomeBreakdown {
                target_failure: 1,
                ..OutcomeBreakdown::default()
            },
            distinct_schedules: 1,
            zero_step_runs: 0,
            confidence_bound_95: None,
            recommended_verify_seeds: None,
            replayed_prior_failures: 0,
            replayed_prior_seeds: Vec::new(),
            provenance: Default::default(),
            unmanaged_threads_observed: 0,
            unmanaged_thread_names: Vec::new(),
            analysis: Some(analysis),
            exhaustive: None,
            guided: None,
            clustering: None,
            why_no_repro: None,
            target: "tests/test_app.py::test_fn".to_string(),
        };

        let outcome = make_outcome(AnalysisResult {
            failing_run_id: "fail0001".to_string(),
            deciding_step: Some(14),
            deciding_range: Some((12, 18)),
            deciding_event: None,
            passing_fork_run_id: None,
            passing_fork_step: None,
            first_divergence: None,
            samples_executed: 4,
            confidence_warning: None,
        });
        let next = build_check_next_pointers(&outcome, None);
        assert_eq!(next[0], "rewind where fail0001 --step 14");

        let range_outcome = make_outcome(AnalysisResult {
            failing_run_id: "fail0001".to_string(),
            deciding_step: None,
            deciding_range: Some((12, 18)),
            deciding_event: None,
            passing_fork_run_id: None,
            passing_fork_step: None,
            first_divergence: None,
            samples_executed: 4,
            confidence_warning: None,
        });
        let range_next = build_check_next_pointers(&range_outcome, None);
        assert_eq!(range_next[0], "rewind where fail0001 --step 12");
    }

    #[test]
    fn build_check_next_pointers_suggests_diff_runs_only_when_passing_baseline_retained() {
        use rewind_core::analysis::{AnalysisResult, FirstDivergenceReport};
        use rewind_core::runner::CheckBatchResult;
        use rewind_core::schema::FailureInfo;

        let mut fail_rec = make_test_record("fail0001", 0, RunStatus::Fail, 10);
        fail_rec.failure = Some(FailureInfo {
            kind: "assertion".to_string(),
            message: "boom".to_string(),
            step: Some(9),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        let pass_rec = make_test_record("pass0001", 1, RunStatus::Pass, 10);

        let make_outcome = |retained_passing: Vec<RunRecord>,
                            passing_fork_run_id: Option<&str>,
                            div_pass_id: Option<&str>| {
            let mut records = vec![fail_rec.clone()];
            records.extend(retained_passing.iter().cloned());
            CheckOutcome {
                batch: CheckBatchResult {
                    records,
                    retained_passing,
                    failed_runs: vec![fail_rec.clone()],
                },
                harness_error_runs: Vec::new(),
                outcome_breakdown: OutcomeBreakdown {
                    target_pass: 0,
                    target_failure: 1,
                    ..OutcomeBreakdown::default()
                },
                distinct_schedules: 1,
                zero_step_runs: 0,
                confidence_bound_95: None,
                recommended_verify_seeds: None,
                replayed_prior_failures: 0,
                replayed_prior_seeds: Vec::new(),
                provenance: Default::default(),
                unmanaged_threads_observed: 0,
                unmanaged_thread_names: Vec::new(),
                analysis: Some(AnalysisResult {
                    failing_run_id: "fail0001".to_string(),
                    deciding_step: Some(4),
                    deciding_range: None,
                    deciding_event: None,
                    passing_fork_run_id: passing_fork_run_id.map(str::to_string),
                    passing_fork_step: None,
                    first_divergence: div_pass_id.map(|id| FirstDivergenceReport {
                        passing_run_id: id.to_string(),
                        step: 4,
                        expected: "a".to_string(),
                        actual: "b".to_string(),
                    }),
                    samples_executed: 4,
                    confidence_warning: None,
                }),
                exhaustive: None,
                guided: None,
                clustering: None,
                why_no_repro: None,
                target: "tests/test_app.py::test_fn".to_string(),
            }
        };

        let with_retained = make_outcome(vec![pass_rec], None, None);
        let next_with_retained = build_check_next_pointers(&with_retained, None);
        assert!(
            next_with_retained
                .iter()
                .any(|c| c == "rewind diff-runs pass0001 fail0001"),
            "{next_with_retained:?}"
        );

        let pruned_div = make_outcome(Vec::new(), None, Some("pruned_pass"));
        let next_pruned = build_check_next_pointers(&pruned_div, None);
        assert!(
            !next_pruned.iter().any(|c| c.contains("rewind diff-runs")),
            "{next_pruned:?}"
        );

        let with_fork = make_outcome(Vec::new(), Some("forkpass"), None);
        let next_with_fork = build_check_next_pointers(&with_fork, None);
        assert!(
            next_with_fork
                .iter()
                .any(|c| c == "rewind diff-runs forkpass fail0001"),
            "{next_with_fork:?}"
        );
    }
}
