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
use rewind_core::bisect_parallel::{
    bisect_parallel_tests, BisectParallelConfig, BisectParallelReport, BisectParallelSingleOutcome,
};
use rewind_core::runner::{execute_single_run, RunMode, RunRequest};
use rewind_core::schema::{
    classify_outcome, OutcomeClass, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
    DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::{resolve_store_dir, RunStore};
use rewindjvm_cli::{JvmBackend, JvmCliExtra};
use rewindpy_cli::{PythonBackend, PythonCliExtra};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// CLI arguments for `rewind bisect-parallel`.
#[derive(Clone, Debug, Args)]
pub struct BisectParallelArgs {
    /// Maximum number of concurrent worker threads per candidate subset.
    #[arg(long, default_value_t = 2, value_name = "N")]
    pub jobs: usize,

    /// Maximum number of uncached subset evaluations permitted during bisection.
    #[arg(long, default_value_t = 100, value_name = "N")]
    pub max_runs: usize,

    /// Target runtime (`auto`, `jvm`, or `python`).
    #[arg(long, value_enum, default_value_t = RuntimeChoice::Auto)]
    pub runtime: RuntimeChoice,

    /// Deterministic scheduler seed for each candidate execution.
    #[arg(long, default_value_t = 0, env = "REWIND_SEED", value_name = "U64")]
    pub seed: u64,

    /// Concurrency scheduling strategy.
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
    pub perturbations: PerturbationArgs,

    #[command(flatten, next_help_heading = "JVM Options")]
    pub jvm: JvmCliExtra,

    #[command(flatten, next_help_heading = "Python Options")]
    pub python: PythonCliExtra,

    /// Candidate tests to delta-debug concurrently (at least 1 test).
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "TESTS",
        help_heading = "Arguments"
    )]
    pub tests: Vec<String>,
}

/// Result of executing `rewind bisect-parallel` against a backend.
#[derive(Clone, Debug)]
pub struct BisectParallelExecution {
    pub report: BisectParallelReport,
    pub store_dir: PathBuf,
}

fn unmanaged_block_ms_from_env() -> u64 {
    std::env::var("REWIND_UNMANAGED_BLOCK_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(2000)
}

/// Execute parallel-collision delta-debugging using `backend` and `RunStore`, retaining only
/// `report.failing_run_ids` and cleaning up ephemeral intermediate/passing runs.
pub fn execute_bisect_parallel_with_backend(
    args: &BisectParallelArgs,
    backend: &(dyn CliBackend + Sync),
) -> Result<BisectParallelExecution> {
    rewind_cli_common::cli::validate_cli_strategy(
        args.strategy,
        args.perturbations.target_bci_set.as_deref(),
    )?;
    if args.tests.is_empty() {
        bail!("bisect-parallel requires at least one test in <TESTS>");
    }
    if args.jobs == 0 {
        bail!("bisect-parallel requires --jobs >= 1");
    }
    if args.max_runs == 0 {
        bail!("bisect-parallel requires --max-runs >= 1");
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

    let cfg = BisectParallelConfig {
        jobs: args.jobs,
        max_runs: args.max_runs,
    };

    let wall_timeout_ms = rewind_cli_common::cli::resolve_wall_timeout_ms(None)?;
    let unmanaged_block_ms = unmanaged_block_ms_from_env();

    // Resolve each candidate test's launch context once upfront so concurrent worker threads in
    // `run_subset_concurrently` launch tests simultaneously without `resolve_for_check` I/O skew.
    let mut resolved_contexts: HashMap<String, (ResolvedRunContext, RunRequest)> = HashMap::new();
    for t in &args.tests {
        if resolved_contexts.contains_key(t) {
            continue;
        }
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
            no_cache: true,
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
            perturbations: args.perturbations.clone(),
            target: vec![t.to_string()],
        };

        let ctx = backend.resolve_for_check(&check_args, timeout_virtual_ns)?;
        let req = RunRequest {
            runtime: ctx.runtime,
            target: ctx.target.clone(),
            mode: RunMode::Check,
            strategy: args.strategy.into(),
            seed: args.seed,
            depth: args.depth,
            max_steps: args.max_steps,
            timeout_virtual_ns,
            debug: args.debug,
            inputs_hash: ctx.inputs_hash.clone(),
            runtime_version: ctx.runtime_version.clone(),
            unmanaged_block_ms,
            target_kind: ctx.target_kind.clone(),
            preempt_on: ctx.preempt_on.clone(),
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
                ctx.timezone.clone()
            },
            locale: if ctx.locale.is_empty() {
                DEFAULT_LOCALE.to_string()
            } else {
                ctx.locale.clone()
            },
            perturbations: ctx.perturbations.clone(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            // Parallel collision detection depends on concurrent sibling tests; bypass single-test ResultCache.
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
        resolved_contexts.insert(t.clone(), (ctx, req));
    }

    let created_run_ids: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let report_res = bisect_parallel_tests(&args.tests, &cfg, |t| {
        let (ctx, req) = resolved_contexts
            .get(t)
            .ok_or_else(|| anyhow::anyhow!("missing pre-resolved context for test '{t}'"))?;

        let rec = execute_single_run(&store, ctx.adapter.as_ref(), req)?;
        if let Ok(mut guard) = created_run_ids.lock() {
            guard.push(rec.run_id.clone());
        }

        let outcome_class = classify_outcome(&rec);
        Ok(BisectParallelSingleOutcome {
            test: t.to_string(),
            passed: outcome_class == OutcomeClass::TargetPass,
            outcome_class: Some(outcome_class),
            run_id: Some(rec.run_id),
            failure_message: rec.failure.map(|f| f.message),
        })
    });

    let created = created_run_ids.into_inner().unwrap_or_default();
    let report = match report_res {
        Ok(report) => {
            let mut retained: HashSet<&str> =
                report.failing_run_ids.iter().map(|s| s.as_str()).collect();
            if let Some(ref invalid_id) = report.invalid_run_id {
                retained.insert(invalid_id.as_str());
            }
            for run_id in &created {
                if !retained.contains(run_id.as_str()) {
                    let _ = store.delete_run(run_id);
                }
            }
            report
        }
        Err(err) => {
            for run_id in &created {
                let _ = store.delete_run(run_id);
            }
            return Err(err);
        }
    };

    Ok(BisectParallelExecution { report, store_dir })
}

fn build_bisect_parallel_next_pointers(
    report: &BisectParallelReport,
    runtime: RuntimeKind,
    junit_mode: bool,
    store: Option<&Path>,
) -> Vec<String> {
    let sflag = store_flag(store);
    if let Some(run_id) = report.failing_run_ids.first() {
        let mut next = vec![
            format!("rewind inspect where {run_id}{sflag}"),
            format!("rewind replay {run_id}{sflag}"),
        ];
        if !report.minimal_set.is_empty() && report.status != "all_passed" {
            let junit_flag = if runtime == RuntimeKind::Jvm && junit_mode {
                " --junit"
            } else {
                ""
            };
            let quoted: Vec<String> = report
                .minimal_set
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

fn write_bisect_parallel_output(
    exec: &BisectParallelExecution,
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
        return flush_ignoring_broken_pipe(out);
    }

    let mut keep = write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "bisect-parallel ({runtime}): status={} (jobs={}, runs={}, cache_hits={}, truncated={})",
            r.status, r.jobs, r.runs_executed, r.cache_hits, r.truncated_by_budget
        ),
    )?;
    if keep {
        if let Some((ref a, ref b)) = r.colliding_pair {
            keep = write_line_ignoring_broken_pipe(out, format_args!("colliding pair: {a} <-> {b}"))?;
        }
    }
    if keep && !r.minimal_set.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("minimal set: {}", r.minimal_set.join(" ")),
        )?;
    }
    if keep && !r.failing_run_ids.is_empty() {
        keep = write_line_ignoring_broken_pipe(
            out,
            format_args!("failing runs: {}", r.failing_run_ids.join(" ")),
        )?;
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
    flush_ignoring_broken_pipe(out)
}

/// CLI handler for `rewind bisect-parallel`.
pub fn handle_bisect_parallel(args: &BisectParallelArgs) -> Result<i32> {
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
            execute_bisect_parallel_with_backend(args, &backend)?
        }
        RuntimeKind::Python => {
            let backend = PythonBackend {
                extra: args.python.clone(),
            };
            execute_bisect_parallel_with_backend(args, &backend)?
        }
    };

    let next = build_bisect_parallel_next_pointers(
        &exec.report,
        runtime,
        args.jvm.junit,
        args.store.as_deref(),
    );
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_bisect_parallel_output(&exec, runtime, &next, args.json, &mut out)?;

    Ok(if exec.report.status == "all_passed" {
        0
    } else {
        1
    })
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
    use std::fs::{self, OpenOptions};
    use std::time::Duration;
    use tempfile::tempdir;

    struct LockCleanup<'a> {
        path: &'a Path,
    }

    impl<'a> Drop for LockCleanup<'a> {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.path);
        }
    }

    struct MockParallelCollisionBackend {
        lock_file: PathBuf,
        collided: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl WorkerAdapter for MockParallelCollisionBackend {
        fn build_command(
            &self,
            req: &RunRequest,
            run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let test = req.target.as_str();
            let passed = if test == "test_b" || test == "test_e" {
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&self.lock_file)
                {
                    Ok(_f) => {
                        let _guard = LockCleanup {
                            path: &self.lock_file,
                        };
                        self.collided
                            .store(false, std::sync::atomic::Ordering::Release);
                        let deadline = std::time::Instant::now() + Duration::from_millis(450);
                        while std::time::Instant::now() < deadline
                            && !self.collided.load(std::sync::atomic::Ordering::Acquire)
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        true
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        self.collided
                            .store(true, std::sync::atomic::Ordering::Release);
                        false
                    }
                    Err(e) => return Err(e.into()),
                }
            } else {
                true
            };

            let events = vec![CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: String::new(),
                res: String::new(),
                detail: test.to_string(),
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
                    kind: "io_collision".to_string(),
                    message: format!("{test} collided on shared temp file"),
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
                cwd: None,
            })
        }
    }

    impl CliBackend for MockParallelCollisionBackend {
        fn tool_name(&self) -> &'static str {
            "mock"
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
                inputs_hash: format!("sha256:{target}"),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                perturbations: args.perturbations.to_config(),
                adapter: Box::new(MockParallelCollisionBackend {
                    lock_file: self.lock_file.clone(),
                    collided: std::sync::Arc::clone(&self.collided),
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
    fn execute_bisect_parallel_finds_colliding_pair_and_cleans_up_ephemeral_runs() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("runs");
        let lock_file = dir.path().join("shared.lock");

        let args = BisectParallelArgs {
            jobs: 2,
            max_runs: 100,
            runtime: RuntimeChoice::Python,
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
            perturbations: PerturbationArgs::default(),
            jvm: JvmCliExtra::default(),
            python: PythonCliExtra::default(),
            tests: vec![
                "test_a".to_string(),
                "test_b".to_string(),
                "test_c".to_string(),
                "test_d".to_string(),
                "test_e".to_string(),
                "test_f".to_string(),
            ],
        };

        let backend = MockParallelCollisionBackend {
            lock_file,
            collided: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let exec = execute_bisect_parallel_with_backend(&args, &backend).unwrap();

        assert_eq!(exec.report.status, "found_pair");
        assert_eq!(
            exec.report.colliding_pair,
            Some(("test_b".to_string(), "test_e".to_string()))
        );
        assert_eq!(
            exec.report.minimal_set,
            vec!["test_b".to_string(), "test_e".to_string()]
        );
        assert!(!exec.report.failing_run_ids.is_empty());

        let store = RunStore::new(store_path);
        let stored_runs = store.list_runs(None, None, 100).unwrap();
        let stored_ids: HashSet<String> = stored_runs.iter().map(|r| r.run_id.clone()).collect();
        let expected_ids: HashSet<String> = exec.report.failing_run_ids.iter().cloned().collect();
        assert_eq!(stored_ids, expected_ids);
        for rec in &stored_runs {
            assert!(!rec.status.is_pass());
            assert!(rec.target == "test_b" || rec.target == "test_e");
        }
    }

    #[test]
    fn bisect_parallel_inconclusive_output_and_next_pointers_surface_invalid_probe() {
        let report = BisectParallelReport {
            status: "inconclusive".to_string(),
            jobs: 2,
            initial_tests: vec!["t0".to_string(), "t1".to_string()],
            minimal_set: Vec::new(),
            colliding_pair: None,
            runs_executed: 2,
            cache_hits: 0,
            truncated_by_budget: false,
            failing_run_ids: Vec::new(),
            invalid_outcome_class: Some(OutcomeClass::TargetNotReached),
            invalid_run_id: Some("run_invalid_par_7".to_string()),
            failure_message: Some(
                "inconclusive: probe returned invalid outcome 'target_not_reached' (run_id=run_invalid_par_7)"
                    .to_string(),
            ),
            history: Vec::new(),
        };
        let next = build_bisect_parallel_next_pointers(&report, RuntimeKind::Python, false, None);
        assert_eq!(
            next,
            vec![
                "rewind inspect where run_invalid_par_7".to_string(),
                "rewind inspect ls".to_string(),
            ]
        );

        let exec = BisectParallelExecution {
            report,
            store_dir: PathBuf::from(".rewind-rt/runs"),
        };
        let mut buf = Vec::new();
        write_bisect_parallel_output(&exec, RuntimeKind::Python, &next, false, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("status=inconclusive"));
        assert!(text.contains("invalid probe: outcome=target_not_reached run=run_invalid_par_7"));
        assert!(text.contains("next: rewind inspect where run_invalid_par_7"));
    }
}
