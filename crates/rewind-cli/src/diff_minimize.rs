use crate::commands::RuntimeChoice;
use crate::pointers::{attach_next_json, print_next_pointers, store_flag};
use anyhow::Result;
use clap::Args;
use rewind_cli_common::cli::SnapshotCliArgs;
use rewind_cli_common::commands::{
    flush_ignoring_broken_pipe, load_recorded_launch_policy, maybe_wrap_launch_policy_adapter,
    write_line_ignoring_broken_pipe, CliBackend,
};
use rewind_core::diff_runs::{diff_runs_from_store, RunDiffOutcome, RunDiffReport};
use rewind_core::events::format_event_summary;
use rewind_core::minimize::{minimize_run, MinimizeConfig, MinimizeReport};
use rewind_core::schema::{CanonicalEvent, RunRecord, RuntimeKind};
use rewind_core::store::{resolve_store_for_run, RunStore};
use rewindjvm_cli::{JvmBackend, JvmCliExtra};
use rewindpy_cli::{PythonBackend, PythonCliExtra};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};

/// CLI arguments for `rewind diff-runs`.
#[derive(Clone, Debug, Args)]
pub struct DiffRunsArgs {
    /// First run ID or unique prefix (>= 4 chars).
    #[arg(value_name = "RUN_A")]
    pub run_a: String,

    /// Second run ID or unique prefix (>= 4 chars).
    #[arg(value_name = "RUN_B")]
    pub run_b: String,

    /// Number of aligned events before and after first divergence to display.
    #[arg(long, default_value_t = 5, value_name = "N")]
    pub context: usize,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,
}

/// CLI arguments for `rewind minimize`.
#[derive(Clone, Debug, Args)]
pub struct MinimizeArgs {
    /// Run ID or unique prefix (>= 4 chars).
    #[arg(value_name = "RUN_ID")]
    pub run_id: String,

    /// Maximum number of candidate evaluations permitted during minimization.
    #[arg(long, default_value_t = 50, value_name = "N")]
    pub max_runs: usize,

    /// Override run store directory.
    #[arg(long, value_name = "PATH")]
    pub store: Option<PathBuf>,

    /// Emit machine-readable JSON including `"next"` pointers.
    #[arg(long)]
    pub json: bool,

    /// Override runtime (`auto` infers from recorded `run.json`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Enable verbose worker debug logging.
    #[arg(long)]
    pub debug: bool,

    /// Parallel worker job count for ddmin candidate evaluation.
    #[arg(long, value_name = "N")]
    pub jobs: Option<usize>,

    /// Disable persistent warm-worker process pooling (`REWIND_NO_WARM_POOL=1`).
    #[arg(long)]
    pub no_warm_pool: bool,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,

    #[command(flatten, next_help_heading = "Snapshot Options")]
    pub snapshot: SnapshotCliArgs,
}

fn unmanaged_block_ms_from_env() -> u64 {
    std::env::var("REWIND_UNMANAGED_BLOCK_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(2000)
}

fn diff_focus_run(report: &RunDiffReport) -> &str {
    if !report.run_b.status.is_pass() {
        &report.run_b.run_id
    } else if !report.run_a.status.is_pass() {
        &report.run_a.run_id
    } else {
        &report.run_b.run_id
    }
}

fn build_diff_runs_next_pointers(
    report: &RunDiffReport,
    context: usize,
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    if let Some(ref div) = report.first_divergence {
        let focus_run = diff_focus_run(report);
        let from = div.step.saturating_sub(context as u64);
        let to = div.step.saturating_add(context as u64);
        vec![
            format!("rewind inspect where {focus_run} --step {}{sflag}", div.step),
            format!("rewind inspect events {focus_run} --from {from} --to {to}{sflag}"),
        ]
    } else {
        vec![
            format!("rewind inspect where {}{sflag}", report.run_a.run_id),
            format!("rewind inspect events {}{sflag}", report.run_a.run_id),
        ]
    }
}

fn format_aligned_side(ev: Option<&CanonicalEvent>) -> String {
    match ev {
        Some(e) => format!("#{} {}", e.step, format_event_summary(e)),
        None => "<EOF>".to_string(),
    }
}

fn write_diff_runs_output(
    outcome: &RunDiffOutcome,
    next: &[String],
    json_mode: bool,
    out: &mut impl Write,
) -> Result<()> {
    let r = &outcome.report;
    if json_mode {
        let mut val = serde_json::to_value(r)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "storeDirA".to_string(),
                Value::String(outcome.store_dir_a.to_string_lossy().into_owned()),
            );
            obj.insert(
                "storeDirB".to_string(),
                Value::String(outcome.store_dir_b.to_string_lossy().into_owned()),
            );
        }
        let val = attach_next_json(val, next.to_vec());
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "diff-runs: {} (status={}, seed={}, steps={}) vs {} (status={}, seed={}, steps={})",
            r.run_a.run_id,
            r.run_a.status,
            r.run_a.seed,
            r.run_a.steps,
            r.run_b.run_id,
            r.run_b.status,
            r.run_b.seed,
            r.run_b.steps
        ),
    )?;

    if keep && r.identical {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "identical: canonical event streams match between {} and {}",
                r.run_a.run_id, r.run_b.run_id
            ),
        )?;
    } else if keep {
        if let Some(ref div) = r.first_divergence {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "first divergence: step={} index={} fields=[{}]",
                    div.step,
                    div.index,
                    div.diff_fields.join(", ")
                ),
            )?;
            if keep {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("  A ({}): {}", r.run_a.run_id, div.summary_a),
                )?;
            }
            if keep {
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("  B ({}): {}", r.run_b.run_id, div.summary_b),
                )?;
            }
        }

        if keep && !r.context_rows.is_empty() {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("context ({} rows):", r.context_rows.len()),
            )?;
            for row in &r.context_rows {
                if !keep {
                    break;
                }
                let marker = if row.is_divergence { ">" } else { " " };
                let diffs = if row.diff_fields.is_empty() {
                    String::new()
                } else {
                    format!(" [diff: {}]", row.diff_fields.join(","))
                };
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "{marker} [{:>4}] A: {} | B: {}{diffs}",
                        row.index,
                        format_aligned_side(row.event_a.as_ref()),
                        format_aligned_side(row.event_b.as_ref())
                    ),
                )?;
            }
        }

        if keep {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "locks: only_blocked_in_a=[{}] only_blocked_in_b=[{}] resource_diffs={}",
                    r.locks.only_blocked_in_a.join(", "),
                    r.locks.only_blocked_in_b.join(", "),
                    r.locks.resource_diffs.len()
                ),
            )?;
            for l in &r.locks.resource_diffs {
                if !keep {
                    break;
                }
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "  lock {}: acq {}->{}, blk {}->{}, rel {}->{}",
                        l.res,
                        l.acquires_a,
                        l.acquires_b,
                        l.blocks_a,
                        l.blocks_b,
                        l.releases_a,
                        l.releases_b
                    ),
                )?;
            }
        }

        if keep {
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!("fields ({} resources):", r.fields.len()),
            )?;
            for f in &r.fields {
                if !keep {
                    break;
                }
                keep = write_line_ignoring_broken_pipe(
                    out,
                    format_args!(
                        "  field {}: reads {}->{}, writes {}->{}, writers=[{}]->[{}]",
                        f.res,
                        f.reads_a,
                        f.reads_b,
                        f.writes_a,
                        f.writes_b,
                        f.writers_a.join(","),
                        f.writers_b.join(",")
                    ),
                )?;
            }
        }

        if keep {
            let mismatch = r
                .clock
                .first_time_mismatch_step
                .map(|s| s.to_string())
                .unwrap_or_else(|| "none".to_string());
            keep = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "clock: a={}ns b={}ns delta={}ns jumps={}->{} sleeps={}->{} first_mismatch_step={}",
                    r.clock.virtual_time_ns_a,
                    r.clock.virtual_time_ns_b,
                    r.clock.time_delta_ns,
                    r.clock.clock_jumps_a,
                    r.clock.clock_jumps_b,
                    r.clock.sleeps_a,
                    r.clock.sleeps_b,
                    mismatch
                ),
            )?;
        }
    }

    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind inspect diff`.
pub fn handle_diff_runs(args: &DiffRunsArgs) -> Result<i32> {
    let outcome = diff_runs_from_store(
        &args.run_a,
        &args.run_b,
        args.store.as_deref(),
        None,
        args.context,
    )?;
    let next = build_diff_runs_next_pointers(&outcome.report, args.context, args.store.as_deref());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_diff_runs_output(&outcome, &next, args.json, &mut out)?;
    Ok(0)
}

fn build_minimize_config(
    args: &MinimizeArgs,
    target_kind: String,
    preempt_on: String,
) -> MinimizeConfig {
    MinimizeConfig {
        max_runs: args.max_runs,
        target_kind,
        preempt_on,
        unmanaged_block_ms: unmanaged_block_ms_from_env(),
        debug: args.debug,
        jobs: args.jobs,
        snapshot: args.snapshot.to_run_config(),
        no_warm_pool: args.no_warm_pool,
    }
}

/// Execute schedule minimization using `backend` against an existing failing run.
pub fn execute_minimize_with_backend(
    args: &MinimizeArgs,
    backend: &dyn CliBackend,
    store: &RunStore,
    orig: &RunRecord,
    orig_dir: &Path,
) -> Result<MinimizeReport> {
    let (adapter, target_kind, preempt_on) = backend.resolve_for_existing(orig)?;
    let policy = load_recorded_launch_policy(orig, Some(orig_dir));
    let adapter = maybe_wrap_launch_policy_adapter(adapter, &policy);
    let cfg = build_minimize_config(args, target_kind, preempt_on);
    minimize_run(store, adapter.as_ref(), orig, orig_dir, &cfg)
}

fn build_minimize_next_pointers(report: &MinimizeReport, store: Option<&Path>) -> Vec<String> {
    let sflag = store_flag(store);
    let min_id = &report.minimized_run_id;
    let orig_id = &report.original_run_id;
    let step_flag = report
        .minimal_switch_points
        .first()
        .map(|p| format!(" --step {}", p.step))
        .unwrap_or_default();
    let second = if min_id != orig_id {
        format!("rewind inspect diff {orig_id} {min_id}{sflag}")
    } else {
        format!("rewind replay {min_id}{sflag}")
    };
    vec![format!("rewind inspect where {min_id}{step_flag}{sflag}"), second]
}

fn write_minimize_output(
    report: &MinimizeReport,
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
        let val = attach_next_json(val, next.to_vec());
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&val)?),
        )?;
        return flush_ignoring_broken_pipe(out);
    }

    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "minimize {} -> {}: {} -> {} switches (status={}, runs={}, steps={} -> {})",
            report.original_run_id,
            report.minimized_run_id,
            report.original_switches,
            report.minimized_switches,
            report.status,
            report.runs_executed,
            report.original_steps,
            report.minimized_steps
        ),
    )?;
    for pt in &report.minimal_switch_points {
        if !keep {
            break;
        }
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("  step {}: {} -> {}", pt.step, pt.from_tid, pt.to_tid),
        )?;
    }
    if keep {
        print_next_pointers(out, next)?;
    }
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind minimize`.
pub fn handle_minimize(args: &MinimizeArgs) -> Result<i32> {
    let (store, orig, orig_dir, store_dir) =
        resolve_store_for_run(&args.run_id, args.store.as_deref(), None)?;
    let runtime = match args.runtime {
        RuntimeChoice::Auto => orig.runtime,
        RuntimeChoice::Jvm => RuntimeKind::Jvm,
        RuntimeChoice::Python => RuntimeKind::Python,
    };

    let report = match runtime {
        RuntimeKind::Jvm => {
            let backend = JvmBackend {
                extra: args.jvm.clone(),
            };
            execute_minimize_with_backend(args, &backend, &store, &orig, &orig_dir)?
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: args.python.clone(),
            };
            execute_minimize_with_backend(args, &backend, &store, &orig, &orig_dir)?
        }
    };

    let next = build_minimize_next_pointers(&report, args.store.as_deref());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_minimize_output(&report, &store_dir, &next, args.json, &mut out)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rewind_cli_common::cli::CheckArgs;
    use rewind_cli_common::commands::ResolvedRunContext;
    use rewind_core::events::{compute_event_hash, serialize_events};
    use rewind_core::runner::{RunMode, RunRequest, WorkerAdapter, WorkerCommand};
    use rewind_core::schedule::{DecisionKind, Schedule, ScheduleStep};
    use rewind_core::schema::{
        CanonicalEvent, EventKind, FailureInfo, PerturbationConfig, RunStatus, StrategyKind,
        WorkerConfig, WorkerResult, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
    };
    use std::fs;
    use tempfile::tempdir;

    struct MockMinimizeBackend;

    impl WorkerAdapter for MockMinimizeBackend {
        fn build_command(
            &self,
            req: &RunRequest,
            run_dir: &Path,
            config_path: &Path,
        ) -> Result<WorkerCommand> {
            let cfg_bytes = fs::read(config_path)?;
            let cfg: WorkerConfig = serde_json::from_slice(&cfg_bytes)?;
            let parent_sched = cfg
                .parent_schedule_path
                .as_deref()
                .map(Path::new)
                .map(Schedule::read_from_file)
                .transpose()?;
            let fork_from = cfg.fork_from_step.unwrap_or(0) as usize;

            let steps: Vec<ScheduleStep> = match (parent_sched, fork_from) {
                (Some(ps), n) if n > 0 => ps.steps.into_iter().take(n).collect(),
                _ => vec![
                    ScheduleStep {
                        thread_id: 1,
                        kind: DecisionKind::Run,
                        clock_advance_ns: None,
                    },
                    ScheduleStep {
                        thread_id: 1,
                        kind: DecisionKind::Run,
                        clock_advance_ns: None,
                    },
                ],
            };

            // Reproduce failure iff the executed schedule contains a `1 -> 2` switch.
            let reproduced = steps
                .windows(2)
                .any(|w| w[0].thread_id == 1 && w[1].thread_id == 2);

            let out_sched = Schedule::new(req.seed, steps.clone());
            out_sched.write_to_file(&run_dir.join("schedule.bin"))?;

            let events = vec![CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: String::new(),
                res: String::new(),
                detail: String::new(),
            }];
            let events_text = serialize_events(&events)?;
            fs::write(run_dir.join("events.jsonl"), &events_text)?;
            let hash = compute_event_hash(&events_text);

            let result = WorkerResult {
                status: if reproduced {
                    RunStatus::Fail
                } else {
                    RunStatus::Pass
                },
                exit_code: if reproduced { 1 } else { 0 },
                steps: steps.len() as u64,
                virtual_time_ns: 0,
                event_count: Some(1),
                event_hash: Some(hash),
                failure: reproduced.then(|| FailureInfo {
                    kind: "assertion_error".to_string(),
                    message: "race reproduced".to_string(),
                    step: Some(steps.len() as u64),
                    thread: Some("T2".to_string()),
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

            let _ = matches!(req.mode, RunMode::Fork { .. });
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "exit 0".to_string()],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    impl CliBackend for MockMinimizeBackend {
        fn tool_name(&self) -> &'static str {
            "mock"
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
                Box::new(MockMinimizeBackend),
                "pytest".to_string(),
                "line".to_string(),
            ))
        }
    }

    #[test]
    fn execute_minimize_with_backend_reduces_switches_and_cleans_up() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("runs");
        let store = RunStore::new(store_path);
        let (orig_id, orig_dir) = store.allocate_run_dir("origfail").unwrap();

        let orig_steps = [1u32, 1, 2, 1, 2, 1]
            .into_iter()
            .map(|tid| ScheduleStep {
                thread_id: tid,
                kind: DecisionKind::Run,
                clock_advance_ns: None,
            })
            .collect();
        let orig_sched = Schedule::new(7, orig_steps);
        orig_sched
            .write_to_file(&orig_dir.join("schedule.bin"))
            .unwrap();

        let events = vec![CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::RunStart,
            op: "start".to_string(),
            loc: String::new(),
            res: String::new(),
            detail: String::new(),
        }];
        let events_bytes = serialize_events(&events).unwrap();
        fs::write(orig_dir.join("events.jsonl"), &events_bytes).unwrap();

        let orig_rec = RunRecord {
            format_version: 1,
            run_id: orig_id.clone(),
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: "tests/test_race.py::test_bug".to_string(),
            command: vec!["python".to_string()],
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
            steps: 6,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: compute_event_hash(&events_bytes),
            failure: Some(FailureInfo {
                kind: "assertion_error".to_string(),
                message: "race reproduced".to_string(),
                step: Some(6),
                thread: Some("T2".to_string()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            started_at_utc: "2026-12-09T00:00:00Z".to_string(),
            duration_ms: 5,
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
        store.write_run_record(&orig_dir, &orig_rec).unwrap();

        let args = MinimizeArgs {
            run_id: orig_id.clone(),
            max_runs: 50,
            store: Some(store.root().to_path_buf()),
            json: false,
            runtime: RuntimeChoice::Auto,
            debug: false,
            jobs: None,
            no_warm_pool: false,
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            snapshot: SnapshotCliArgs::default(),
        };

        let report =
            execute_minimize_with_backend(&args, &MockMinimizeBackend, &store, &orig_rec, &orig_dir)
                .unwrap();

        assert_eq!(report.status, "minimized");
        assert_eq!(report.original_run_id, orig_id);
        assert_eq!(report.original_switches, 4);
        assert_eq!(report.minimized_switches, 1);
        assert!(report.minimized_steps < report.original_steps);
        assert_eq!(report.minimal_switch_points.len(), 1);
        assert_eq!(report.minimal_switch_points[0].from_tid, "T1");
        assert_eq!(report.minimal_switch_points[0].to_tid, "T2");
        assert_ne!(report.minimized_run_id, orig_id);

        // Only original and minimized runs should remain in the store.
        let runs = store.list_runs(None, None, 100).unwrap();
        let ids: Vec<&str> = runs.iter().map(|r| r.run_id.as_str()).collect();
        assert_eq!(runs.len(), 2);
        assert!(ids.contains(&orig_id.as_str()));
        assert!(ids.contains(&report.minimized_run_id.as_str()));
    }

    #[test]
    fn minimize_args_parses_jobs_and_wires_to_config() {
        use clap::Parser;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: MinimizeArgs,
        }

        let parsed = Wrap::try_parse_from(["minimize", "run1234", "--jobs", "4"]).unwrap();
        assert_eq!(parsed.args.jobs, Some(4));
        let cfg = build_minimize_config(&parsed.args, "junit".to_string(), "sync".to_string());
        assert_eq!(cfg.jobs, Some(4));

        let parsed_default = Wrap::try_parse_from(["minimize", "run1234"]).unwrap();
        assert_eq!(parsed_default.args.jobs, None);
        let cfg_default = build_minimize_config(
            &parsed_default.args,
            "junit".to_string(),
            "sync".to_string(),
        );
        assert_eq!(cfg_default.jobs, None);
    }

    #[test]
    fn minimize_args_parses_snapshot_mode_turbo_and_forwards_to_config() {
        use clap::Parser;
        use rewind_core::snapshot::SnapshotMode;

        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            args: MinimizeArgs,
        }

        let parsed = Wrap::try_parse_from([
            "minimize",
            "run1234",
            "--snapshot-mode",
            "turbo",
            "--criu-vm",
            "rewind-criu",
            "--snapshot-threshold-steps",
            "42",
        ])
        .unwrap();
        let cfg = build_minimize_config(&parsed.args, "junit".to_string(), "sync".to_string());
        assert_eq!(cfg.snapshot.mode, SnapshotMode::Turbo);
        assert_eq!(cfg.snapshot.criu_vm.as_deref(), Some("rewind-criu"));
        assert_eq!(cfg.snapshot.threshold_steps, Some(42));
    }
}
