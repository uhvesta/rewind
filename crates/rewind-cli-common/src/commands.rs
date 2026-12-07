use crate::cli::{parse_duration_ns, CheckArgs, CliCommand, EventsArgs, ForkArgs, LsArgs, ReplayArgs, RewindCli};
use anyhow::Result;
use clap::Args;
use rewind_core::analysis::{analyze_failure, AnalysisResult};
use rewind_core::events::format_event_summary;
use rewind_core::runner::{
    execute_check_batch, execute_single_run, write_junit_xml, RunMode, RunRequest, WorkerAdapter,
};
use rewind_core::schema::{CanonicalEvent, EventKind, RunRecord, RunStatus, RuntimeKind, StrategyKind};
use rewind_core::store::{resolve_store_dir, RunStore};
use serde::Serialize;

pub struct ResolvedRunContext {
    pub runtime: RuntimeKind,
    pub runtime_version: String,
    pub target: String,
    pub target_kind: String,
    pub preempt_on: String,
    pub inputs_hash: String,
    pub adapter: Box<dyn WorkerAdapter>,
}

pub trait CliBackend {
    fn tool_name(&self) -> &'static str;

    fn resolve_for_check(
        &self,
        args: &CheckArgs,
        timeout_virtual_ns: u64,
    ) -> Result<ResolvedRunContext>;

    fn resolve_for_existing(&self, record: &RunRecord) -> Result<(Box<dyn WorkerAdapter>, String, String)>;
}

fn unmanaged_block_ms_from_env() -> u64 {
    std::env::var("REWIND_UNMANAGED_BLOCK_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(2000)
}

pub fn run_cli<E: Args>(cli: RewindCli<E>, backend: &dyn CliBackend) -> i32 {
    match dispatch(cli.command, backend) {
        Ok(code) => code,
        Err(err) => {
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
        CliCommand::Events(args) => handle_events(&args),
        CliCommand::Ls(args) => handle_ls(&args),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckJsonOutput<'a> {
    total_schedules: usize,
    passed: usize,
    failed: usize,
    first_failure: Option<&'a RunRecord>,
    analysis: Option<&'a AnalysisResult>,
    retained_passing: &'a [RunRecord],
    failed_runs: &'a [RunRecord],
}

fn resolve_jobs(jobs: Option<usize>) -> usize {
    jobs.filter(|&n| n > 0).unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    })
}

fn handle_check(args: &CheckArgs, backend: &dyn CliBackend) -> Result<i32> {
    let timeout_virtual_ns = parse_duration_ns(&args.timeout_virtual)?;
    let ctx = backend.resolve_for_check(args, timeout_virtual_ns)?;
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let jobs = resolve_jobs(args.jobs);

    let template_req = RunRequest {
        runtime: ctx.runtime,
        target: ctx.target.clone(),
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
    };

    let batch = execute_check_batch(
        &store,
        ctx.adapter.as_ref(),
        &template_req,
        args.seeds,
        Some(jobs),
        args.keep_passing,
    )?;

    if let Some(junit_path) = &args.junit_xml {
        write_junit_xml(junit_path, &ctx.target, &batch.records)?;
    }

    let total = batch.records.len();
    let failed_count = batch.failed_runs.len();
    let passed_count = total - failed_count;

    let first_failure = batch.failed_runs.first();
    let analysis = if !args.no_analyze {
        if let Some(fail_rec) = first_failure {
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
        } else {
            None
        }
    } else {
        None
    };

    if args.json {
        let payload = CheckJsonOutput {
            total_schedules: total,
            passed: passed_count,
            failed: failed_count,
            first_failure,
            analysis: analysis.as_ref(),
            retained_passing: &batch.retained_passing,
            failed_runs: &batch.failed_runs,
        };
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else if let Some(fail_rec) = first_failure {
        println!(
            "{total} schedules: {passed_count} passed, {failed_count} failed (first failure: seed {}, run {})",
            fail_rec.seed, fail_rec.run_id
        );
        if let Some(failure) = &fail_rec.failure {
            println!("failure [{}]: {}", failure.kind, failure.message);
            if let Some(dl) = &failure.deadlock {
                let chain: Vec<String> = dl
                    .cycle
                    .iter()
                    .map(|e| format!("{} (holds [{}], waits_for {})", e.thread, e.holds.join(","), e.waits_for))
                    .collect();
                println!("deadlock cycle: {}", chain.join(" -> "));
            }
        }
        if let Some(an) = &analysis {
            if let Some(ds) = an.deciding_step {
                if let Some(ev) = &an.deciding_event {
                    let loc = if ev.loc.is_empty() { "<unknown>" } else { &ev.loc };
                    let detail = if ev.detail.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", ev.detail)
                    };
                    println!(
                        "step {} decides it: {} at {} {}{}",
                        ds, ev.tid, loc, ev.op, detail
                    );
                } else {
                    println!("step {ds} decides it");
                }
            } else if let Some((lo, hi)) = an.deciding_range {
                println!("steps {lo}..={hi} decide it");
            }
            if let Some(div) = &an.first_divergence {
                println!(
                    "first divergence from passing run {} at step {}: expected [{}], actual [{}]",
                    div.passing_run_id, div.step, div.expected, div.actual
                );
            }
            if let (Some(pid), Some(pstep)) = (&an.passing_fork_run_id, an.passing_fork_step) {
                println!(
                    "passing fork at step {pstep}: run {pid} ({} fork {} --from {pstep})",
                    backend.tool_name(),
                    fail_rec.run_id
                );
            }
        }
        println!("replay with: {} replay {}", backend.tool_name(), fail_rec.run_id);
    } else {
        println!("{total} schedules: {passed_count} passed, 0 failed");
    }

    Ok(if failed_count == 0 { 0 } else { 1 })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplayJsonOutput<'a> {
    identical: bool,
    parent_run_id: &'a str,
    run: &'a RunRecord,
}

fn handle_replay(args: &ReplayArgs, backend: &dyn CliBackend) -> Result<i32> {
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let (parent, parent_dir) = match store.read_run_record(&args.run_id) {
        Ok(res) => res,
        Err(e) => {
            eprintln!("error: {e:#}");
            return Ok(1);
        }
    };

    let (adapter, target_kind, preempt_on) = backend.resolve_for_existing(&parent)?;
    let max_steps = args.max_steps.unwrap_or(parent.max_steps);
    let timeout_virtual_ns = match &args.timeout_virtual {
        Some(dur) => parse_duration_ns(dur)?,
        None => parent.timeout_virtual_ns,
    };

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
        inputs_hash: parent.inputs_hash.clone(),
        runtime_version: parent.runtime_version.clone(),
        unmanaged_block_ms: unmanaged_block_ms_from_env(),
        target_kind,
        preempt_on,
    };

    let rec = execute_single_run(&store, adapter.as_ref(), &req)?;

    let identical = rec.status != RunStatus::Divergence
        && rec.status != RunStatus::Error
        && rec.event_hash == parent.event_hash;

    if args.json {
        let payload = ReplayJsonOutput {
            identical,
            parent_run_id: &parent.run_id,
            run: &rec,
        };
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else if identical {
        println!(
            "identical: {} events over {} steps (run {}, {})",
            rec.event_count, rec.steps, rec.run_id, rec.event_hash
        );
    } else if rec.status == RunStatus::Divergence {
        if let Some(div) = rec.failure.as_ref().and_then(|f| f.divergence.as_ref()) {
            println!(
                "divergence at step {} (run {}): expected [{}], actual [{}]",
                div.step, rec.run_id, div.expected, div.actual
            );
        } else {
            println!("divergence detected (run {})", rec.run_id);
        }
    } else if let Some(failure) = &rec.failure {
        eprintln!("replay error (run {}): {}", rec.run_id, failure.message);
    }

    if identical {
        Ok(0)
    } else if rec.status == RunStatus::Divergence {
        Ok(2)
    } else {
        Ok(1)
    }
}

fn handle_fork(args: &ForkArgs, backend: &dyn CliBackend) -> Result<i32> {
    let from_step = args.resolve_from_step()?;
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let (parent, parent_dir) = store.read_run_record(&args.run_id)?;
    let (adapter, target_kind, preempt_on) = backend.resolve_for_existing(&parent)?;

    let strategy: StrategyKind = args
        .strategy
        .map(Into::into)
        .unwrap_or(match parent.strategy {
            StrategyKind::Pct | StrategyKind::Random => parent.strategy,
            _ => StrategyKind::Pct,
        });
    let seed = args.seed.unwrap_or_else(|| parent.seed.wrapping_add(1));
    let depth = args.depth.unwrap_or(parent.depth);
    let max_steps = args.max_steps.unwrap_or(parent.max_steps);
    let timeout_virtual_ns = match &args.timeout_virtual {
        Some(dur) => parse_duration_ns(dur)?,
        None => parent.timeout_virtual_ns,
    };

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
        inputs_hash: parent.inputs_hash.clone(),
        runtime_version: parent.runtime_version.clone(),
        unmanaged_block_ms: unmanaged_block_ms_from_env(),
        target_kind,
        preempt_on,
    };

    let rec = execute_single_run(&store, adapter.as_ref(), &req)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&rec)?);
    } else {
        println!(
            "fork {} from {}@{}: status={} seed={} steps={} events={}",
            rec.run_id, parent.run_id, from_step, rec.status, rec.seed, rec.steps, rec.event_count
        );
        if let Some(failure) = &rec.failure {
            println!("failure [{}]: {}", failure.kind, failure.message);
        }
    }

    Ok(match rec.status {
        RunStatus::Pass => 0,
        RunStatus::Divergence => 2,
        _ => 1,
    })
}

fn handle_events(args: &EventsArgs) -> Result<i32> {
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let (_rec, run_dir) = match store.read_run_record(&args.run_id) {
        Ok(res) => res,
        Err(e) => {
            eprintln!("error: {e:#}");
            return Ok(1);
        }
    };

    let kind_filter = match &args.kind {
        Some(k) => match EventKind::from_str_name(k) {
            Some(parsed) => Some(parsed),
            None => anyhow::bail!("unknown event kind '{k}'"),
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

    if args.json {
        println!("{}", serde_json::to_string_pretty(&filtered)?);
    } else {
        for ev in &filtered {
            println!(
                "{:>6} t={:<10} {}",
                ev.step,
                ev.t,
                format_event_summary(ev)
            );
        }
    }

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
    if args.json {
        println!("{}", serde_json::to_string_pretty(&runs)?);
    } else if runs.is_empty() {
        println!("no runs in {}", store.root().display());
    } else {
        println!(
            "{:<12} {:<15} {:<8} {:<10} {:<8} {}",
            "RUN_ID", "STATUS", "STRAT", "SEED", "STEPS", "TARGET"
        );
        for r in &runs {
            println!(
                "{:<12} {:<15} {:<8} {:<10} {:<8} {}",
                r.run_id,
                r.status.to_string(),
                r.strategy.to_string(),
                r.seed,
                r.steps,
                r.target
            );
        }
    }

    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
