use crate::runner::{execute_single_run, RunMode, RunRequest, WorkerAdapter};
use crate::schema::{
    RunRecord, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use crate::store::RunStore;
use anyhow::{bail, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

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
    };

    let stop_flag = AtomicBool::new(false);
    let run_task = |(fork_step, seed): (u64, u64)| -> Result<Option<(u64, u64, RunRecord)>> {
        if cfg.stop_on_fail && stop_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        let req = build_req(fork_step, seed);
        let rec = match execute_single_run(store, adapter, &req) {
            Ok(r) => r,
            Err(err) => {
                stop_flag.store(true, Ordering::Release);
                return Err(err);
            }
        };
        if cfg.stop_on_fail && !rec.status.is_pass() {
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
    let mut passed = 0usize;
    let mut failed_runs = Vec::new();

    for (_, _, rec) in executed {
        if rec.status.is_pass() {
            passed += 1;
            if !cfg.keep_passing {
                let _ = store.delete_run(&rec.run_id);
            }
        } else {
            failed_runs.push(rec);
        }
    }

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
{{"status":"fail","exitCode":1,"steps":2,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"boom at fork $fork_step","step":2,"thread":"T0","location":"x.py:2","deadlock":null,"divergence":null}}}}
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
}
