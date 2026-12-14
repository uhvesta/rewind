use crate::runner::{
    create_warm_pool_with_options, execute_run_with_optional_warm_pool, RunMode, RunRequest,
    WorkerAdapter,
};
use crate::schema::{
    classify_outcome, OutcomeBreakdown, OutcomeClass, RunRecord, StrategyKind, DEFAULT_LOCALE,
    DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use crate::store::RunStore;
use anyhow::{bail, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Configuration for a windowed fork sweep across `[from_step, to_step]`.
#[derive(Clone, Debug)]
pub struct ForkSweepConfig {
    pub from_step: u64,
    pub to_step: u64,
    pub stride: u64,
    pub seeds_per_step: u64,
    pub base_seed: u64,
    pub strategy: StrategyKind,
    pub stop_on_fail: bool,
    pub keep_passing: bool,
    pub jobs: Option<usize>,
    pub target_kind: String,
    pub preempt_on: String,
    pub granularity: String,
    pub max_steps: u64,
    pub depth: Option<u32>,
    pub timeout_virtual_ns: Option<u64>,
    pub debug: bool,
    pub unmanaged_block_ms: u64,
    pub wall_timeout_ms: u64,
    pub snapshot: crate::snapshot::SnapshotRunConfig,
    pub no_warm_pool: bool,
}

impl Default for ForkSweepConfig {
    fn default() -> Self {
        Self {
            from_step: 0,
            to_step: u64::MAX,
            stride: 1,
            seeds_per_step: 1,
            base_seed: 0,
            strategy: StrategyKind::Wakeup,
            stop_on_fail: true,
            keep_passing: false,
            jobs: None,
            target_kind: String::new(),
            preempt_on: String::new(),
            granularity: String::new(),
            max_steps: 0,
            depth: None,
            timeout_virtual_ns: None,
            debug: false,
            unmanaged_block_ms: 2000,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        }
    }
}

/// Summary of a windowed fork sweep across `[from_step, to_step]`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkSweepResult {
    pub parent_run_id: String,
    pub from_step: u64,
    pub to_step: u64,
    pub stride: u64,
    pub total_executed: usize,
    pub passed: usize,
    pub failed_runs: Vec<RunRecord>,
    pub first_failure: Option<RunRecord>,
    #[serde(default)]
    pub outcome_breakdown: OutcomeBreakdown,
}

/// Sweep `(fork_step, seed)` across `from_step, from_step + stride, ..., min(to_step, parent.steps)`
/// × `base_seed .. base_seed + seeds_per_step`, pruning passing ephemeral forks unless
/// `cfg.keep_passing` is true and retaining all failing runs.
pub fn execute_fork_sweep(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    parent_record: &RunRecord,
    parent_dir: &Path,
    cfg: &ForkSweepConfig,
) -> Result<ForkSweepResult> {
    if cfg.stride == 0 {
        bail!("fork-sweep stride must be >= 1");
    }
    if cfg.seeds_per_step == 0 {
        bail!("fork-sweep seeds must be >= 1");
    }
    if cfg.from_step > cfg.to_step {
        bail!(
            "fork-sweep invalid window: from ({}) > to ({})",
            cfg.from_step,
            cfg.to_step
        );
    }
    if cfg.from_step > parent_record.steps {
        bail!(
            "fork-sweep from step ({}) exceeds parent run {} steps ({})",
            cfg.from_step,
            parent_record.run_id,
            parent_record.steps
        );
    }

    let clamped_to_step = cfg.to_step.min(parent_record.steps);

    let mut tasks: Vec<(u64, u64)> = Vec::new();
    let mut cur = cfg.from_step;
    while cur <= clamped_to_step {
        for i in 0..cfg.seeds_per_step {
            tasks.push((cur, cfg.base_seed.wrapping_add(i)));
        }
        match cur.checked_add(cfg.stride) {
            Some(next) => cur = next,
            None => break,
        }
    }

    let granularity = if !cfg.granularity.is_empty() {
        cfg.granularity.clone()
    } else if !parent_record.granularity.is_empty() {
        parent_record.granularity.clone()
    } else {
        "full".to_string()
    };

    let virtual_cpus = if parent_record.virtual_cpus == 0 {
        DEFAULT_VIRTUAL_CPUS
    } else {
        parent_record.virtual_cpus
    };
    let timezone = if parent_record.timezone.is_empty() {
        DEFAULT_TIMEZONE.to_string()
    } else {
        parent_record.timezone.clone()
    };
    let locale = if parent_record.locale.is_empty() {
        DEFAULT_LOCALE.to_string()
    } else {
        parent_record.locale.clone()
    };
    let max_steps = if cfg.max_steps == 0 {
        parent_record.max_steps
    } else {
        cfg.max_steps
    };
    let depth = cfg.depth.unwrap_or(parent_record.depth);
    let timeout_virtual_ns = cfg
        .timeout_virtual_ns
        .unwrap_or(parent_record.timeout_virtual_ns);
    let unmanaged_block_ms = if cfg.unmanaged_block_ms == 0 {
        2000
    } else {
        cfg.unmanaged_block_ms
    };

    let build_req = |fork_step: u64, seed: u64| RunRequest {
        runtime: parent_record.runtime,
        target: parent_record.target.clone(),
        mode: RunMode::Fork {
            parent_run_id: parent_record.run_id.clone(),
            parent_dir: parent_dir.to_path_buf(),
            from_step: fork_step,
        },
        strategy: cfg.strategy,
        seed,
        depth,
        max_steps,
        timeout_virtual_ns,
        debug: cfg.debug,
        inputs_hash: parent_record.inputs_hash.clone(),
        runtime_version: parent_record.runtime_version.clone(),
        unmanaged_block_ms,
        target_kind: cfg.target_kind.clone(),
        preempt_on: cfg.preempt_on.clone(),
        detect_external_io: parent_record.detect_external_io,
        fail_on_external_io: parent_record.fail_on_external_io,
        fault_inject: parent_record.fault_inject.clone(),
        granularity: granularity.clone(),
        virtual_cpus,
        timezone: timezone.clone(),
        locale: locale.clone(),
        perturbations: parent_record.perturbations.clone(),
        pct_horizon: None,
        conflict_sites: Vec::new(),
        first_concurrent_step: None,
        last_concurrent_step: None,
        pass_fast: false,
        no_cache: false,
        wall_timeout_ms: cfg.wall_timeout_ms,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
        port_isolation: false,
        port_range_base: None,
        port_range_size: None,
        netns: false,
        snapshot: cfg.snapshot.clone(),
        no_warm_pool: cfg.no_warm_pool,
    };

    let warm_pool = if tasks.len() > 1 {
        let sample_req = build_req(tasks[0].0, tasks[0].1);
        create_warm_pool_with_options(
            adapter,
            &sample_req,
            tasks.len(),
            cfg.jobs,
            cfg.no_warm_pool,
            cfg.stop_on_fail,
        )?
    } else {
        None
    };

    let stop_flag = AtomicBool::new(false);
    let run_seq = AtomicUsize::new(0);
    let run_task = |(fork_step, seed): (u64, u64)| -> Result<Option<(u64, u64, RunRecord)>> {
        if cfg.stop_on_fail && stop_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        let req = build_req(fork_step, seed);
        let run_index = run_seq.fetch_add(1, Ordering::Relaxed);
        let rec = match execute_run_with_optional_warm_pool(
            store,
            adapter,
            &req,
            run_index,
            warm_pool.as_ref(),
        ) {
            Ok(r) => r,
            Err(err) => {
                stop_flag.store(true, Ordering::Release);
                return Err(err);
            }
        };
        if cfg.stop_on_fail && classify_outcome(&rec) == OutcomeClass::TargetFailure {
            stop_flag.store(true, Ordering::Release);
        }
        Ok(Some((fork_step, seed, rec)))
    };

    let mut executed: Vec<(u64, u64, RunRecord)> = match cfg.jobs {
        Some(n) if n > 1 => {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(n).build()?;
            pool.install(|| tasks.into_par_iter().map(run_task).collect::<Result<Vec<_>>>())?
                .into_iter()
                .flatten()
                .collect()
        }
        _ => {
            let mut out = Vec::new();
            for task in tasks {
                if let Some(item) = run_task(task)? {
                    out.push(item);
                }
                if cfg.stop_on_fail && stop_flag.load(Ordering::Acquire) {
                    break;
                }
            }
            out
        }
    };

    executed.sort_by_key(|(fork_step, seed, _)| (*fork_step, *seed));

    let total_executed = executed.len();
    let mut outcome_breakdown = OutcomeBreakdown::default();
    let mut failed_runs = Vec::new();

    for (_, _, rec) in executed {
        let outcome = classify_outcome(&rec);
        outcome_breakdown.add_outcome(outcome);
        match outcome {
            OutcomeClass::TargetPass => {
                if !cfg.keep_passing {
                    let _ = store.delete_run(&rec.run_id);
                }
            }
            OutcomeClass::TargetFailure => {
                failed_runs.push(rec);
            }
            OutcomeClass::HarnessError
            | OutcomeClass::EnvironmentFailure
            | OutcomeClass::InstrumentationAbort
            | OutcomeClass::TargetNotReached
            | OutcomeClass::StepBudgetExhausted => {}
        }
    }

    let passed = outcome_breakdown.target_pass;
    let first_failure = failed_runs.first().cloned();

    Ok(ForkSweepResult {
        parent_run_id: parent_record.run_id.clone(),
        from_step: cfg.from_step,
        to_step: clamped_to_step,
        stride: cfg.stride,
        total_executed,
        passed,
        failed_runs,
        first_failure,
        outcome_breakdown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::serialize_events;
    use crate::runner::WorkerCommand;
    use crate::schema::{CanonicalEvent, EventKind, PerturbationConfig, RunStatus, RuntimeKind};
    use std::fs;
    use tempfile::tempdir;

    struct SweepMockAdapter {
        fail_steps: Vec<u64>,
    }

    impl WorkerAdapter for SweepMockAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let fail_list = self
                .fail_steps
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            let script = format!(
                r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")
strategy=$(sed -n 's/.*"strategy": *"\([^"]*\)".*/\1/p' "$cfg")

cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
EOF
i=1
while [ "$i" -le "$fork_step" ]; do
  echo "{{\"step\":$i,\"t\":0,\"tid\":\"T0\",\"kind\":\"STEP\",\"op\":\"line\",\"loc\":\"x.py:$i\",\"res\":\"\",\"detail\":\"strategy=$strategy\"}}" >> "$run_dir/events.jsonl"
  i=$((i + 1))
done

should_fail=0
for fs_item in {fail_list}; do
  if [ "$fork_step" = "$fs_item" ]; then
    should_fail=1
  fi
done

if [ "$should_fail" = "1" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":2,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"boom at fork $fork_step","step":2,"thread":"T0","location":{{"file":"x.py","line":2,"function":null}},"deadlock":null,"divergence":null}}}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":0,"failure":null}}
EOF
  exit 0
fi
"#
            );

            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    fn seed_parent_run(store: &RunStore, steps: u64) -> (RunRecord, std::path::PathBuf) {
        let (run_id, run_dir) = store.allocate_run_dir("parent01").unwrap();
        let mut events = vec![CanonicalEvent {
            step: 0,
            t: 0,
            tid: "T0".to_string(),
            kind: EventKind::RunStart,
            op: "start".to_string(),
            loc: String::new(),
            res: String::new(),
            detail: String::new(),
        }];
        for s in 1..=steps {
            events.push(CanonicalEvent {
                step: s,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::Step,
                op: "line".to_string(),
                loc: format!("x.py:{s}"),
                res: String::new(),
                detail: String::new(),
            });
        }
        fs::write(
            run_dir.join("events.jsonl"),
            serialize_events(&events).unwrap(),
        )
        .unwrap();

        let rec = RunRecord {
            format_version: 1,
            run_id,
            runtime: RuntimeKind::Python,
            runtime_version: "3.12.0".to_string(),
            target: "x.py::test_race".to_string(),
            command: vec!["python".to_string()],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps,
            virtual_time_ns: 0,
            event_count: events.len() as u64,
            event_hash: "sha256:parent".to_string(),
            failure: None,
            started_at_utc: "2026-12-09T00:00:00Z".to_string(),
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
        (rec, run_dir)
    }

    #[test]
    fn fork_sweep_finds_failure_stops_early_and_prunes_passing_forks() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let (parent, parent_dir) = seed_parent_run(&store, 10);
        let adapter = SweepMockAdapter {
            fail_steps: vec![4, 6],
        };

        // Sweep [2, 12] with stride 2: planned steps are 2, 4, 6, 8, 10 (12 clamped to 10).
        // With stop_on_fail=true, it runs step 2 (pass), step 4 (fail), and stops!
        let cfg = ForkSweepConfig {
            from_step: 2,
            to_step: 12,
            stride: 2,
            seeds_per_step: 1,
            base_seed: 7,
            strategy: StrategyKind::Wakeup,
            stop_on_fail: true,
            keep_passing: false,
            jobs: Some(1),
            ..Default::default()
        };
        let res = execute_fork_sweep(&store, &adapter, &parent, &parent_dir, &cfg).unwrap();
        assert_eq!(res.parent_run_id, parent.run_id);
        assert_eq!(res.from_step, 2);
        assert_eq!(res.to_step, 10);
        assert_eq!(res.stride, 2);
        assert_eq!(res.total_executed, 2);
        assert_eq!(res.passed, 1);
        assert_eq!(res.failed_runs.len(), 1);
        let first = res.first_failure.as_ref().expect("first failure");
        assert_eq!(first.fork_from_step, Some(4));
        assert_eq!(first.strategy, StrategyKind::Wakeup);
        assert_eq!(first.seed, 7);

        // Passing fork was pruned; only parent + failing fork remain in store.
        let runs = store.list_runs(None, None, 50).unwrap();
        assert_eq!(runs.len(), 2);
    }

    #[test]
    fn fork_sweep_keep_going_parallel_collects_all_failures_with_pct_sync() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let (parent, parent_dir) = seed_parent_run(&store, 8);
        let adapter = SweepMockAdapter {
            fail_steps: vec![3, 7],
        };

        let cfg = ForkSweepConfig {
            from_step: 1,
            to_step: 8,
            stride: 2, // steps 1, 3, 5, 7
            seeds_per_step: 2,
            base_seed: 10,
            strategy: StrategyKind::PctSync,
            stop_on_fail: false,
            keep_passing: false,
            jobs: Some(2),
            ..Default::default()
        };
        let res = execute_fork_sweep(&store, &adapter, &parent, &parent_dir, &cfg).unwrap();
        assert_eq!(res.total_executed, 8);
        assert_eq!(res.passed, 4);
        assert_eq!(res.failed_runs.len(), 4);
        let steps_and_seeds: Vec<(Option<u64>, u64)> = res
            .failed_runs
            .iter()
            .map(|r| (r.fork_from_step, r.seed))
            .collect();
        assert_eq!(
            steps_and_seeds,
            vec![(Some(3), 10), (Some(3), 11), (Some(7), 10), (Some(7), 11)]
        );
        assert_eq!(
            res.first_failure.as_ref().unwrap().strategy,
            StrategyKind::PctSync
        );
    }

    #[test]
    fn fork_sweep_validates_bounds_and_stride() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let (parent, parent_dir) = seed_parent_run(&store, 5);
        let adapter = SweepMockAdapter { fail_steps: vec![] };

        let bad_window = ForkSweepConfig {
            from_step: 4,
            to_step: 2,
            ..Default::default()
        };
        assert!(execute_fork_sweep(&store, &adapter, &parent, &parent_dir, &bad_window).is_err());

        let past_end = ForkSweepConfig {
            from_step: 6,
            to_step: 10,
            ..Default::default()
        };
        assert!(execute_fork_sweep(&store, &adapter, &parent, &parent_dir, &past_end).is_err());

        let zero_stride = ForkSweepConfig {
            from_step: 1,
            to_step: 5,
            stride: 0,
            ..Default::default()
        };
        assert!(execute_fork_sweep(&store, &adapter, &parent, &parent_dir, &zero_stride).is_err());
    }

    #[test]
    fn fork_sweep_excludes_non_target_outcomes_from_passed_and_failed_runs() {
        struct MixedForkAdapter;
        impl WorkerAdapter for MixedForkAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
EOF
i=1
while [ "$i" -le "$fork_step" ]; do
  echo "{\"step\":$i,\"t\":0,\"tid\":\"T0\",\"kind\":\"STEP\",\"op\":\"line\",\"loc\":\"x.py:$i\",\"res\":\"\",\"detail\":\"\"}" >> "$run_dir/events.jsonl"
  i=$((i + 1))
done
case "$fork_step" in
  1)
    cat > "$run_dir/.worker_result.json" <<EOF
{"status":"unmanaged_error","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"unmanaged_error","message":"raw thread","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
    exit 1
    ;;
  2)
    cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"bind_collision","message":"Address already in use","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
    exit 1
    ;;
  3)
    cat > "$run_dir/.worker_result.json" <<EOF
{"status":"harness_error","exitCode":2,"steps":0,"virtualTimeNs":0,"failure":{"kind":"missing_agent_jar","message":"missing jar","step":null,"thread":null,"location":null,"deadlock":null,"divergence":null}}
EOF
    exit 2
    ;;
  4)
    cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"targetReached":false,"failure":null}
EOF
    exit 0
    ;;
  5)
    cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
    exit 0
    ;;
  *)
    cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"real bug","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
    exit 1
    ;;
esac
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let (parent, parent_dir) = seed_parent_run(&store, 6);
        let cfg = ForkSweepConfig {
            from_step: 1,
            to_step: 6,
            stride: 1,
            seeds_per_step: 1,
            stop_on_fail: true,
            keep_passing: false,
            jobs: Some(1),
            ..Default::default()
        };
        let res = execute_fork_sweep(&store, &MixedForkAdapter, &parent, &parent_dir, &cfg).unwrap();
        assert_eq!(res.total_executed, 6);
        assert_eq!(res.passed, 1);
        assert_eq!(res.failed_runs.len(), 1);
        assert_eq!(res.failed_runs[0].fork_from_step, Some(6));
        assert_eq!(res.outcome_breakdown.target_pass, 1);
        assert_eq!(res.outcome_breakdown.target_failure, 1);
        assert_eq!(res.outcome_breakdown.instrumentation_abort, 1);
        assert_eq!(res.outcome_breakdown.environment_failure, 1);
        assert_eq!(res.outcome_breakdown.harness_error, 1);
        assert_eq!(res.outcome_breakdown.target_not_reached, 1);
    }

    #[test]
    fn fork_sweep_forwards_snapshot_turbo_into_run_requests() {
        use std::sync::Mutex;

        struct CaptureSnapshotAdapter {
            seen_modes: Mutex<Vec<crate::snapshot::SnapshotMode>>,
        }
        impl WorkerAdapter for CaptureSnapshotAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.seen_modes.lock().unwrap().push(req.snapshot.mode);
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
grep -q '"turboPrefixUntilStep": 4' "$cfg" || { echo "missing turboPrefixUntilStep" >&2; exit 2; }
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}
{"step":1,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"x.py:1","res":"","detail":""}
{"step":2,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"x.py:2","res":"","detail":""}
{"step":3,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"x.py:3","res":"","detail":""}
{"step":4,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"x.py:4","res":"","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":4,"virtualTimeNs":0,"failure":null}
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

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let (parent, parent_dir) = seed_parent_run(&store, 5);
        let adapter = CaptureSnapshotAdapter {
            seen_modes: Mutex::new(Vec::new()),
        };
        let cfg = ForkSweepConfig {
            from_step: 4,
            to_step: 4,
            stride: 1,
            seeds_per_step: 1,
            snapshot: crate::snapshot::SnapshotRunConfig {
                mode: crate::snapshot::SnapshotMode::Turbo,
                ..Default::default()
            },
            ..Default::default()
        };
        let res = execute_fork_sweep(&store, &adapter, &parent, &parent_dir, &cfg).unwrap();
        assert_eq!(res.passed, 1);
        assert_eq!(
            *adapter.seen_modes.lock().unwrap(),
            vec![crate::snapshot::SnapshotMode::Turbo]
        );
    }

    #[test]
    fn fork_sweep_reuses_warm_worker_pool_and_respects_no_warm_pool() {
        use std::collections::BTreeSet;
        use std::fs;

        struct WarmSweepAdapter {
            pid_log: std::path::PathBuf,
        }

        impl WorkerAdapter for WarmSweepAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = format!(
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")
if [ -z "$fork_step" ]; then fork_step=0; fi
echo "oneshot:$$" >> "{log}"
cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
EOF
i=1
while [ "$i" -le "$fork_step" ]; do
  echo "{{\"step\":$i,\"t\":0,\"tid\":\"T0\",\"kind\":\"STEP\",\"op\":\"line\",\"loc\":\"x.py:$i\",\"res\":\"\",\"detail\":\"\"}}" >> "$run_dir/events.jsonl"
  i=$((i + 1))
done
if [ "$fork_step" -eq 4 ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":$fork_step,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"boom","step":$fork_step,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":$fork_step,"virtualTimeNs":0,"failure":null}}
EOF
  exit 0
fi
"#,
                    log = self.pid_log.display()
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }

            fn build_server_command(&self, _req: &RunRequest) -> Result<Option<WorkerCommand>> {
                let script = format!(
                    r#"
while IFS= read -r line; do
  case "$line" in
    *'"op":"ping"'*)
      printf '{{"op":"pong","ok":true}}\n'
      ;;
    *'"op":"shutdown"'*)
      exit 0
      ;;
    *'"op":"run"'*)
      run_dir=$(printf '%s\n' "$line" | sed -n 's/.*"runDir":"\([^"]*\)".*/\1/p')
      fork_step=$(printf '%s\n' "$line" | sed -n 's/.*"forkFromStep":\([0-9]*\).*/\1/p')
      if [ -z "$fork_step" ]; then fork_step=0; fi
      echo "warm:$$" >> "{log}"
      cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
EOF
      i=1
      while [ "$i" -le "$fork_step" ]; do
        echo "{{\"step\":$i,\"t\":0,\"tid\":\"T0\",\"kind\":\"STEP\",\"op\":\"line\",\"loc\":\"x.py:$i\",\"res\":\"\",\"detail\":\"\"}}" >> "$run_dir/events.jsonl"
        i=$((i + 1))
      done
      if [ "$fork_step" -eq 4 ]; then
        printf '{{"status":"fail","exitCode":1,"steps":%s,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"boom","step":%s,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}\n' "$fork_step" "$fork_step"
      else
        printf '{{"status":"pass","exitCode":0,"steps":%s,"virtualTimeNs":0,"failure":null}}\n' "$fork_step"
      fi
      ;;
  esac
done
"#,
                    log = self.pid_log.display()
                );
                Ok(Some(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                }))
            }
        }

        let dir = tempdir().unwrap();
        let store1 = RunStore::new(dir.path().join("runs1"));
        let (parent1, parent_dir1) = seed_parent_run(&store1, 6);
        let pid_log1 = dir.path().join("pids1.log");
        let adapter1 = WarmSweepAdapter {
            pid_log: pid_log1.clone(),
        };

        let cfg1 = ForkSweepConfig {
            from_step: 1,
            to_step: 5,
            stride: 1,
            seeds_per_step: 1,
            stop_on_fail: false,
            jobs: Some(1),
            ..Default::default()
        };
        let res1 = execute_fork_sweep(&store1, &adapter1, &parent1, &parent_dir1, &cfg1).unwrap();
        assert_eq!(res1.total_executed, 5);
        assert_eq!(res1.failed_runs.len(), 1);
        assert_eq!(res1.failed_runs[0].fork_from_step, Some(4));

        let log1 = fs::read_to_string(&pid_log1).unwrap();
        let warm_pids: BTreeSet<&str> = log1
            .lines()
            .filter_map(|l| l.strip_prefix("warm:"))
            .collect();
        assert_eq!(warm_pids.len(), 1, "expected 1 warm server PID: {log1}");
        assert_eq!(
            log1.lines().filter(|l| l.starts_with("warm:")).count(),
            5,
            "expected all 5 steps to run on warm server: {log1}"
        );

        let store2 = RunStore::new(dir.path().join("runs2"));
        let (parent2, parent_dir2) = seed_parent_run(&store2, 6);
        let pid_log2 = dir.path().join("pids2.log");
        let adapter2 = WarmSweepAdapter {
            pid_log: pid_log2.clone(),
        };

        let cfg2 = ForkSweepConfig {
            from_step: 1,
            to_step: 5,
            stride: 1,
            seeds_per_step: 1,
            stop_on_fail: false,
            jobs: Some(1),
            no_warm_pool: true,
            ..Default::default()
        };
        let res2 = execute_fork_sweep(&store2, &adapter2, &parent2, &parent_dir2, &cfg2).unwrap();
        assert_eq!(res2.total_executed, 5);
        assert_eq!(res2.failed_runs.len(), 1);

        let log2 = fs::read_to_string(&pid_log2).unwrap();
        assert!(!log2.lines().any(|l| l.starts_with("warm:")));
        assert_eq!(log2.lines().filter(|l| l.starts_with("oneshot:")).count(), 5);
    }
}
