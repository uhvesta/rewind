use crate::cli::{
    parse_duration_ns, resolve_wall_timeout_ms, CheckArgs, CliCommand, CliStrategy, EventsArgs,
    ForkArgs, ForkSweepArgs, LsArgs, ReplayArgs, RewindCli,
};
use anyhow::Result;
use clap::Args;
use rewind_core::analysis::{analyze_failure, AnalysisResult};
use rewind_core::cluster::{cluster_runs, ClusterReport};
use rewind_core::events::format_event_summary;
use rewind_core::exhaustive::{execute_exhaustive_check, ExhaustiveConfig, ExhaustiveReport};
use rewind_core::fork_sweep::{execute_fork_sweep, ForkSweepConfig, ForkSweepResult};
use rewind_core::guided::{execute_guided_check, GuidedReport};
use rewind_core::runner::{
    execute_check_batch_portfolio, execute_single_run, write_junit_xml, CheckBatchResult, RunMode,
    RunRequest, WorkerAdapter, DETERMINISTIC_PORTFOLIO,
};
use rewind_core::schema::{
    CanonicalEvent, EventKind, PerturbationConfig, RunRecord, RunStatus, RuntimeKind,
    StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
};
use rewind_core::store::{resolve_store_dir, RunStore};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

pub struct ResolvedRunContext {
    pub runtime: RuntimeKind,
    pub runtime_version: String,
    pub target: String,
    pub target_kind: String,
    pub preempt_on: String,
    pub inputs_hash: String,
    pub virtual_cpus: u32,
    pub timezone: String,
    pub locale: String,
    pub perturbations: PerturbationConfig,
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
        CliCommand::ForkSweep(args) => handle_fork_sweep(&args, backend),
        CliCommand::Events(args) => handle_events(&args),
        CliCommand::Ls(args) => handle_ls(&args),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckJsonOutput<'a> {
    total_schedules: usize,
    distinct_schedules: usize,
    passed: usize,
    failed: usize,
    first_failure: Option<&'a RunRecord>,
    analysis: Option<&'a AnalysisResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exhaustive: Option<&'a ExhaustiveReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guided: Option<&'a GuidedReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clustering: Option<&'a ClusterReport>,
    retained_passing: &'a [RunRecord],
    failed_runs: &'a [RunRecord],
}

pub fn count_distinct_schedules(records: &[RunRecord]) -> usize {
    records
        .iter()
        .map(|r| r.event_hash.as_str())
        .filter(|h| !h.is_empty())
        .collect::<HashSet<&str>>()
        .len()
}

fn resolve_jobs(jobs: Option<usize>) -> usize {
    jobs.filter(|&n| n > 0).unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    })
}

pub struct CheckOutcome {
    pub batch: CheckBatchResult,
    pub distinct_schedules: usize,
    pub analysis: Option<AnalysisResult>,
    pub exhaustive: Option<ExhaustiveReport>,
    pub guided: Option<GuidedReport>,
    pub clustering: Option<ClusterReport>,
    pub target: String,
}

pub struct ReplayOutcome {
    pub parent_run_id: String,
    pub parent_failure_step: Option<u64>,
    pub parent_replayable: Option<bool>,
    pub run: RunRecord,
    pub identical: bool,
    pub store_dir: PathBuf,
}

pub struct ForkOutcome {
    pub parent_run_id: String,
    pub from_step: u64,
    pub run: RunRecord,
    pub store_dir: PathBuf,
}

pub struct ForkSweepOutcome {
    pub result: ForkSweepResult,
    pub store_dir: PathBuf,
}

pub fn execute_check_with_backend(
    args: &CheckArgs,
    backend: &dyn CliBackend,
) -> Result<CheckOutcome> {
    let timeout_virtual_ns = parse_duration_ns(&args.timeout_virtual)?;
    let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;
    let effective_args = args.with_resolved_perturbations();
    let mut ctx = backend.resolve_for_check(&effective_args, timeout_virtual_ns)?;
    if effective_args.all_deterministic {
        ctx.perturbations.spurious_wakeups = true;
        ctx.perturbations.stale_reads = true;
        ctx.perturbations.listdir_shuffle = true;
        ctx.perturbations.detect_lock_cycles = true;
        ctx.perturbations.detect_races = true;
        ctx.perturbations.check_state_leak = true;
        ctx.perturbations.collection_shuffle = true;
        ctx.perturbations.check_static_mutation = true;
        ctx.perturbations.detect_port_leaks = true;
        ctx.perturbations.detect_check_then_act = true;
    }
    let store = RunStore::new(resolve_store_dir(effective_args.store.as_deref()));
    let jobs = resolve_jobs(effective_args.jobs);

    let fault_inject: Vec<String> = effective_args
        .fault_inject
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let template_req = RunRequest {
        runtime: ctx.runtime,
        target: ctx.target.clone(),
        mode: RunMode::Check,
        strategy: effective_args.strategy.into(),
        seed: effective_args.seed,
        depth: effective_args.depth,
        max_steps: effective_args.max_steps,
        timeout_virtual_ns,
        debug: effective_args.debug,
        inputs_hash: ctx.inputs_hash,
        runtime_version: ctx.runtime_version,
        unmanaged_block_ms: unmanaged_block_ms_from_env(),
        target_kind: ctx.target_kind,
        preempt_on: ctx.preempt_on,
        detect_external_io: effective_args.detect_external_io,
        fail_on_external_io: effective_args.fail_on_external_io,
        fault_inject,
        granularity: effective_args.granularity.as_str().to_string(),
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
        no_cache: effective_args.no_cache,
        wall_timeout_ms,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
    };

    let (batch, exhaustive, guided) = if effective_args.strategy == CliStrategy::Exhaustive {
        let cfg = ExhaustiveConfig {
            max_preemptions: effective_args.max_preemptions,
            max_runs: if effective_args.seeds == 50 {
                256
            } else {
                effective_args.seeds as usize
            },
            keep_passing: effective_args.keep_passing,
            jobs: Some(jobs),
            branch_probe_seeds: 4,
        };
        let rep = execute_exhaustive_check(&store, ctx.adapter.as_ref(), &template_req, &cfg)?;
        let batch = CheckBatchResult {
            records: rep.records.clone(),
            retained_passing: rep.retained_passing.clone(),
            failed_runs: rep.failed_runs.clone(),
        };
        (batch, Some(rep), None)
    } else if effective_args.strategy == CliStrategy::Guided {
        let rep = execute_guided_check(
            &store,
            ctx.adapter.as_ref(),
            &template_req,
            effective_args.seeds,
            effective_args.keep_passing,
        )?;
        let batch = CheckBatchResult {
            records: rep.records.clone(),
            retained_passing: rep.retained_passing.clone(),
            failed_runs: rep.failed_runs.clone(),
        };
        (batch, None, Some(rep))
    } else {
        let portfolio = if effective_args.uses_deterministic_portfolio() {
            Some(DETERMINISTIC_PORTFOLIO)
        } else {
            None
        };

        let batch = execute_check_batch_portfolio(
            &store,
            ctx.adapter.as_ref(),
            &template_req,
            effective_args.seeds,
            Some(jobs),
            effective_args.keep_passing,
            portfolio,
        )?;
        (batch, None, None)
    };

    if let Some(junit_path) = &args.junit_xml {
        write_junit_xml(junit_path, &ctx.target, &batch.records)?;
    }

    let analysis = if !args.no_analyze {
        if let Some(fail_rec) = batch.failed_runs.first() {
            let skip_schedule_analysis = matches!(
                fail_rec.failure.as_ref().map(|f| f.kind.as_str()),
                Some("resource_leak" | "state_leak")
            );
            if skip_schedule_analysis {
                None
            } else {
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
            }
        } else {
            None
        }
    } else {
        None
    };

    let clustering = if !batch.failed_runs.is_empty() {
        let mut deciding_locs = BTreeMap::new();
        if let Some(an) = &analysis {
            if let Some(ev) = &an.deciding_event {
                if !ev.loc.is_empty() {
                    deciding_locs.insert(an.failing_run_id.clone(), ev.loc.clone());
                }
            }
        }
        Some(cluster_runs(&store, &batch.records, &deciding_locs)?)
    } else {
        None
    };

    let distinct_schedules = count_distinct_schedules(&batch.records);

    Ok(CheckOutcome {
        batch,
        distinct_schedules,
        analysis,
        exhaustive,
        guided,
        clustering,
        target: ctx.target,
    })
}

fn handle_check(args: &CheckArgs, backend: &dyn CliBackend) -> Result<i32> {
    let outcome = execute_check_with_backend(args, backend)?;
    let failed_count = outcome.batch.failed_runs.len();

    {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        write_check_output(
            &outcome.batch,
            outcome.analysis.as_ref(),
            outcome.exhaustive.as_ref(),
            outcome.guided.as_ref(),
            outcome.clustering.as_ref(),
            backend.tool_name(),
            args.json,
            &mut out,
        )?;
    }

    Ok(if failed_count == 0 { 0 } else { 1 })
}

fn write_strategy_summaries(
    exhaustive: Option<&ExhaustiveReport>,
    guided: Option<&GuidedReport>,
    out: &mut impl Write,
    mut keep_writing: bool,
) -> Result<bool> {
    if keep_writing {
        if let Some(ex) = exhaustive {
            keep_writing = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "exhaustive (max_preemptions={}): explored={} pruned_equivalent={} pruned_bound={} exhaustive_proven={}",
                    ex.max_preemptions,
                    ex.explored,
                    ex.pruned_equivalent,
                    ex.pruned_preemption_bound,
                    ex.exhaustive_proven,
                ),
            )?;
        }
    }
    if keep_writing {
        if let Some(gd) = guided {
            keep_writing = write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "guided: unique_causal_edges={} (read_from={}, lock_order={}, sync_handoff={}) corpus_size={}",
                    gd.unique_edges,
                    gd.read_from_edges,
                    gd.lock_order_edges,
                    gd.sync_handoff_edges,
                    gd.corpus_size,
                ),
            )?;
        }
    }
    Ok(keep_writing)
}

fn write_clustering_summary(
    clustering: Option<&ClusterReport>,
    out: &mut impl Write,
    mut keep_writing: bool,
) -> Result<bool> {
    if keep_writing {
        if let Some(cl) = clustering {
            keep_writing = write_line_ignoring_broken_pipe(
                out,
                format_args!("clustering: {}", cl.summary),
            )?;
            if keep_writing {
                if let Some(top) = cl.ordering_predicates.first() {
                    keep_writing = write_line_ignoring_broken_pipe(
                        out,
                        format_args!(
                            "top ordering predicate: {} (score={:.2}, P(fail|order)={:.2} vs {:.2}, support={})",
                            top.predicate,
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
    Ok(keep_writing)
}

#[allow(clippy::too_many_arguments)]
fn write_check_output(
    batch: &CheckBatchResult,
    analysis: Option<&AnalysisResult>,
    exhaustive: Option<&ExhaustiveReport>,
    guided: Option<&GuidedReport>,
    clustering: Option<&ClusterReport>,
    tool_name: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let total = batch.records.len();
    let distinct = count_distinct_schedules(&batch.records);
    let failed_count = batch.failed_runs.len();
    let passed_count = total - failed_count;
    let first_failure = batch.failed_runs.first();
    let has_non_replayable = batch.failed_runs.iter().any(|r| !r.is_replayable())
        || batch.records.iter().any(|r| !r.is_replayable());
    let non_replayable_note = if has_non_replayable {
        " (non-replayable: unmanaged block)"
    } else {
        ""
    };

    if json {
        let payload = CheckJsonOutput {
            total_schedules: total,
            distinct_schedules: distinct,
            passed: passed_count,
            failed: failed_count,
            first_failure,
            analysis,
            exhaustive,
            guided,
            clustering,
            retained_passing: &batch.retained_passing,
            failed_runs: &batch.failed_runs,
        };
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&payload)?),
        )?;
    } else if let Some(fail_rec) = first_failure {
        let mut keep_writing = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{total} schedules ({distinct} distinct): {passed_count} passed, {failed_count} failed (first failure: seed {}, run {}){non_replayable_note}",
                fail_rec.seed, fail_rec.run_id
            ),
        )?;
        if keep_writing {
            if let Some(failure) = &fail_rec.failure {
                keep_writing = write_line_ignoring_broken_pipe(
                    out,
                    format_args!("failure [{}]: {}", failure.kind, failure.message),
                )?;
                if keep_writing {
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
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!("deadlock cycle: {}", chain.join(" -> ")),
                        )?;
                    }
                }
            }
        }
        if keep_writing {
            if let Some(an) = analysis {
                if let Some(ds) = an.deciding_step {
                    if let Some(ev) = &an.deciding_event {
                        let loc = if ev.loc.is_empty() { "<unknown>" } else { &ev.loc };
                        let detail = if ev.detail.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", ev.detail)
                        };
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "step {} decides it: {} at {} {}{}",
                                ds, ev.tid, loc, ev.op, detail
                            ),
                        )?;
                    } else {
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!("step {ds} decides it"),
                        )?;
                    }
                } else if let Some((lo, hi)) = an.deciding_range {
                    keep_writing = write_line_ignoring_broken_pipe(
                        out,
                        format_args!("steps {lo}..={hi} decide it"),
                    )?;
                }
                if keep_writing {
                    if let Some(div) = &an.first_divergence {
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "first divergence from passing run {} at step {}: expected [{}], actual [{}]",
                                div.passing_run_id, div.step, div.expected, div.actual
                            ),
                        )?;
                    }
                }
                if keep_writing {
                    if let (Some(pid), Some(pstep)) =
                        (&an.passing_fork_run_id, an.passing_fork_step)
                    {
                        keep_writing = write_line_ignoring_broken_pipe(
                            out,
                            format_args!(
                                "passing fork at step {pstep}: run {pid} ({} fork {} --from {pstep})",
                                tool_name, fail_rec.run_id
                            ),
                        )?;
                    }
                }
            }
        }
        keep_writing = write_clustering_summary(clustering, out, keep_writing)?;
        keep_writing = write_strategy_summaries(exhaustive, guided, out, keep_writing)?;
        if keep_writing {
            write_line_ignoring_broken_pipe(
                out,
                format_args!("replay with: {} replay {}", tool_name, fail_rec.run_id),
            )?;
        }
    } else {
        let keep_writing = write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "{total} schedules ({distinct} distinct): {passed_count} passed, 0 failed{non_replayable_note}"
            ),
        )?;
        let _ = write_strategy_summaries(exhaustive, guided, out, keep_writing)?;
    }

    flush_ignoring_broken_pipe(out)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplayJsonOutput<'a> {
    identical: bool,
    parent_run_id: &'a str,
    run: &'a RunRecord,
}

pub fn execute_replay_with_backend(
    args: &ReplayArgs,
    backend: &dyn CliBackend,
    store: &RunStore,
    parent: &RunRecord,
    parent_dir: PathBuf,
) -> Result<ReplayOutcome> {
    let (adapter, target_kind, preempt_on) = backend.resolve_for_existing(parent)?;
    let max_steps = args.max_steps.unwrap_or(parent.max_steps);
    let timeout_virtual_ns = match &args.timeout_virtual {
        Some(dur) => parse_duration_ns(dur)?,
        None => parent.timeout_virtual_ns,
    };
    let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;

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
        detect_external_io: parent.detect_external_io,
        fail_on_external_io: parent.fail_on_external_io,
        fault_inject: parent.fault_inject.clone(),
        granularity: args
            .granularity
            .map(|g| g.as_str().to_string())
            .unwrap_or_else(|| {
                if parent.granularity.is_empty() {
                    "full".to_string()
                } else {
                    parent.granularity.clone()
                }
            }),
        virtual_cpus: if parent.virtual_cpus == 0 {
            DEFAULT_VIRTUAL_CPUS
        } else {
            parent.virtual_cpus
        },
        timezone: if parent.timezone.is_empty() {
            DEFAULT_TIMEZONE.to_string()
        } else {
            parent.timezone.clone()
        },
        locale: if parent.locale.is_empty() {
            DEFAULT_LOCALE.to_string()
        } else {
            parent.locale.clone()
        },
        perturbations: parent.perturbations.clone(),
        pct_horizon: None,
        conflict_sites: Vec::new(),
        first_concurrent_step: None,
        last_concurrent_step: None,
        pass_fast: false,
        no_cache: false,
        wall_timeout_ms,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
    };

    let rec = execute_single_run(store, adapter.as_ref(), &req)?;

    let identical = rec.status != RunStatus::Divergence
        && rec.status != RunStatus::Error
        && rec.event_hash == parent.event_hash;

    let parent_failure_step = parent
        .failure
        .as_ref()
        .and_then(|f| f.step.or_else(|| f.divergence.as_ref().map(|d| d.step)));

    Ok(ReplayOutcome {
        parent_run_id: parent.run_id.clone(),
        parent_failure_step,
        parent_replayable: parent.replayable,
        run: rec,
        identical,
        store_dir: store.root().to_path_buf(),
    })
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

    let outcome = execute_replay_with_backend(args, backend, &store, &parent, parent_dir)?;
    let rec = &outcome.run;
    let identical = outcome.identical;

    {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        write_replay_output(
            &outcome.parent_run_id,
            outcome.parent_replayable,
            rec,
            identical,
            args.json,
            &mut out,
        )?;
    }
    if !args.json && !identical && rec.status != RunStatus::Divergence {
        if let Some(failure) = &rec.failure {
            let non_replayable_note =
                if !rec.is_replayable() || outcome.parent_replayable == Some(false) {
                    " (non-replayable: unmanaged block)"
                } else {
                    ""
                };
            eprintln!(
                "replay error (run {}): {}{non_replayable_note}",
                rec.run_id, failure.message
            );
        }
    }

    if identical {
        Ok(0)
    } else if rec.status == RunStatus::Divergence {
        Ok(2)
    } else {
        Ok(1)
    }
}

fn write_replay_output(
    parent_run_id: &str,
    parent_replayable: Option<bool>,
    rec: &RunRecord,
    identical: bool,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let non_replayable_note = if !rec.is_replayable() || parent_replayable == Some(false) {
        " (non-replayable: unmanaged block)"
    } else {
        ""
    };
    if json {
        let payload = ReplayJsonOutput {
            identical,
            parent_run_id,
            run: rec,
        };
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(&payload)?),
        )?;
    } else if identical {
        write_line_ignoring_broken_pipe(
            out,
            format_args!(
                "identical: {} events over {} steps (run {}, {}){non_replayable_note}",
                rec.event_count, rec.steps, rec.run_id, rec.event_hash
            ),
        )?;
    } else if rec.status == RunStatus::Divergence {
        if let Some(div) = rec.failure.as_ref().and_then(|f| f.divergence.as_ref()) {
            write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "divergence at step {} (run {}): expected [{}], actual [{}]{non_replayable_note}",
                    div.step, rec.run_id, div.expected, div.actual
                ),
            )?;
        } else {
            write_line_ignoring_broken_pipe(
                out,
                format_args!("divergence detected (run {}){non_replayable_note}", rec.run_id),
            )?;
        }
    } else if !non_replayable_note.is_empty() {
        write_line_ignoring_broken_pipe(
            out,
            format_args!("replay status {} (run {}){non_replayable_note}", rec.status, rec.run_id),
        )?;
    }

    flush_ignoring_broken_pipe(out)
}

pub fn execute_fork_with_backend(
    args: &ForkArgs,
    backend: &dyn CliBackend,
    store: &RunStore,
    parent: &RunRecord,
    parent_dir: PathBuf,
    from_step: u64,
) -> Result<ForkOutcome> {
    let (adapter, target_kind, preempt_on) = backend.resolve_for_existing(parent)?;

    let strategy: StrategyKind = args
        .strategy
        .map(Into::into)
        .unwrap_or(match parent.strategy {
            StrategyKind::Pct
            | StrategyKind::Random
            | StrategyKind::Wakeup
            | StrategyKind::PctSync
            | StrategyKind::Conflict
            | StrategyKind::Starve
            | StrategyKind::Exhaustive
            | StrategyKind::Guided => parent.strategy,
            _ => StrategyKind::Pct,
        });
    let seed = args.seed.unwrap_or_else(|| parent.seed.wrapping_add(1));
    let depth = args.depth.unwrap_or(parent.depth);
    let max_steps = args.max_steps.unwrap_or(parent.max_steps);
    let timeout_virtual_ns = match &args.timeout_virtual {
        Some(dur) => parse_duration_ns(dur)?,
        None => parent.timeout_virtual_ns,
    };
    let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;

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
        detect_external_io: parent.detect_external_io,
        fail_on_external_io: parent.fail_on_external_io,
        fault_inject: parent.fault_inject.clone(),
        granularity: args
            .granularity
            .map(|g| g.as_str().to_string())
            .unwrap_or_else(|| {
                if parent.granularity.is_empty() {
                    "full".to_string()
                } else {
                    parent.granularity.clone()
                }
            }),
        virtual_cpus: if parent.virtual_cpus == 0 {
            DEFAULT_VIRTUAL_CPUS
        } else {
            parent.virtual_cpus
        },
        timezone: if parent.timezone.is_empty() {
            DEFAULT_TIMEZONE.to_string()
        } else {
            parent.timezone.clone()
        },
        locale: if parent.locale.is_empty() {
            DEFAULT_LOCALE.to_string()
        } else {
            parent.locale.clone()
        },
        perturbations: parent.perturbations.clone(),
        pct_horizon: None,
        conflict_sites: Vec::new(),
        first_concurrent_step: None,
        last_concurrent_step: None,
        pass_fast: false,
        no_cache: false,
        wall_timeout_ms,
        forced_step: None,
        forced_tid: None,
        record_branch_points: false,
    };

    let rec = execute_single_run(store, adapter.as_ref(), &req)?;

    Ok(ForkOutcome {
        parent_run_id: parent.run_id.clone(),
        from_step,
        run: rec,
        store_dir: store.root().to_path_buf(),
    })
}

fn handle_fork(args: &ForkArgs, backend: &dyn CliBackend) -> Result<i32> {
    let from_step = args.resolve_from_step()?;
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let (parent, parent_dir) = store.read_run_record(&args.run_id)?;
    let outcome = execute_fork_with_backend(args, backend, &store, &parent, parent_dir, from_step)?;

    {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        write_fork_output(&outcome.parent_run_id, from_step, &outcome.run, args.json, &mut out)?;
    }

    Ok(match outcome.run.status {
        RunStatus::Pass => 0,
        RunStatus::Divergence => 2,
        _ => 1,
    })
}

fn write_fork_output(
    parent_run_id: &str,
    from_step: u64,
    rec: &RunRecord,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json {
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(rec)?),
        )?;
    } else if write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "fork {} from {}@{}: status={} seed={} steps={} events={}",
            rec.run_id, parent_run_id, from_step, rec.status, rec.seed, rec.steps, rec.event_count
        ),
    )? {
        if let Some(failure) = &rec.failure {
            write_line_ignoring_broken_pipe(
                out,
                format_args!("failure [{}]: {}", failure.kind, failure.message),
            )?;
        }
    }

    flush_ignoring_broken_pipe(out)
}

pub fn execute_fork_sweep_with_backend(
    args: &ForkSweepArgs,
    backend: &dyn CliBackend,
    store: &RunStore,
    parent: &RunRecord,
    parent_dir: PathBuf,
) -> Result<ForkSweepOutcome> {
    let (adapter, target_kind, preempt_on) = backend.resolve_for_existing(parent)?;
    let timeout_virtual_ns = match &args.timeout_virtual {
        Some(dur) => Some(parse_duration_ns(dur)?),
        None => None,
    };
    let wall_timeout_ms = resolve_wall_timeout_ms(args.wall_timeout.as_deref())?;
    let granularity = args
        .granularity
        .map(|g| g.as_str().to_string())
        .unwrap_or_else(|| {
            if parent.granularity.is_empty() {
                "full".to_string()
            } else {
                parent.granularity.clone()
            }
        });

    let cfg = ForkSweepConfig {
        from_step: args.from,
        to_step: args.to,
        stride: args.stride,
        seeds_per_step: args.seeds,
        base_seed: args.seed,
        strategy: args.strategy.into(),
        stop_on_fail: !args.keep_going,
        keep_passing: args.keep_passing,
        jobs: args.jobs,
        target_kind,
        preempt_on,
        granularity,
        max_steps: args.max_steps.unwrap_or(parent.max_steps),
        depth: args.depth,
        timeout_virtual_ns,
        debug: args.debug,
        unmanaged_block_ms: unmanaged_block_ms_from_env(),
        wall_timeout_ms,
    };

    let result = execute_fork_sweep(store, adapter.as_ref(), parent, &parent_dir, &cfg)?;
    Ok(ForkSweepOutcome {
        result,
        store_dir: store.root().to_path_buf(),
    })
}

fn handle_fork_sweep(args: &ForkSweepArgs, backend: &dyn CliBackend) -> Result<i32> {
    let store = RunStore::new(resolve_store_dir(args.store.as_deref()));
    let (parent, parent_dir) = store.read_run_record(&args.run_id)?;
    let outcome = execute_fork_sweep_with_backend(args, backend, &store, &parent, parent_dir)?;
    let res = &outcome.result;

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if args.json {
        write_line_ignoring_broken_pipe(
            &mut out,
            format_args!("{}", serde_json::to_string_pretty(res)?),
        )?;
    } else if write_line_ignoring_broken_pipe(
        &mut out,
        format_args!(
            "fork-sweep {} [{}..={} stride={}]: {} executed, {} passed, {} failed",
            res.parent_run_id,
            res.from_step,
            res.to_step,
            res.stride,
            res.total_executed,
            res.passed,
            res.failed_runs.len()
        ),
    )? {
        if let Some(fail) = &res.first_failure {
            let msg = fail
                .failure
                .as_ref()
                .map(|f| format!("{} [{}]: {}", fail.run_id, f.kind, f.message))
                .unwrap_or_else(|| fail.run_id.clone());
            let _ = write_line_ignoring_broken_pipe(
                &mut out,
                format_args!(
                    "first failure at step {} seed={}: {}",
                    fail.fork_from_step.unwrap_or(0),
                    fail.seed,
                    msg
                ),
            )?;
        }
    }
    flush_ignoring_broken_pipe(&mut out)?;

    Ok(if res.failed_runs.is_empty() { 0 } else { 1 })
}

pub fn write_line_ignoring_broken_pipe(
    out: &mut impl Write,
    args: std::fmt::Arguments<'_>,
) -> Result<bool> {
    match writeln!(out, "{args}") {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub fn flush_ignoring_broken_pipe(out: &mut impl Write) -> Result<()> {
    match out.flush() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn write_events_output(
    events: &[CanonicalEvent],
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json {
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(events)?),
        )?;
    } else {
        for ev in events {
            if !write_line_ignoring_broken_pipe(
                out,
                format_args!("{:>6} t={:<10} {}", ev.step, ev.t, format_event_summary(ev)),
            )? {
                break;
            }
        }
    }
    flush_ignoring_broken_pipe(out)
}

fn write_ls_output(
    runs: &[RunRecord],
    store_root: &Path,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    if json {
        write_line_ignoring_broken_pipe(
            out,
            format_args!("{}", serde_json::to_string_pretty(runs)?),
        )?;
    } else if runs.is_empty() {
        write_line_ignoring_broken_pipe(
            out,
            format_args!("no runs in {}", store_root.display()),
        )?;
    } else if write_line_ignoring_broken_pipe(
        out,
        format_args!(
            "{:<12} {:<15} {:<8} {:<10} {:<8} {}",
            "RUN_ID", "STATUS", "STRAT", "SEED", "STEPS", "TARGET"
        ),
    )? {
        for r in runs {
            if !write_line_ignoring_broken_pipe(
                out,
                format_args!(
                    "{:<12} {:<15} {:<8} {:<10} {:<8} {}",
                    r.run_id,
                    r.status.to_string(),
                    r.strategy.to_string(),
                    r.seed,
                    r.steps,
                    r.target
                ),
            )? {
                break;
            }
        }
    }
    flush_ignoring_broken_pipe(out)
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

    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_events_output(&filtered, args.json, &mut out)?;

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
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    write_ls_output(&runs, store.root(), args.json, &mut out)?;

    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "rewind_cli_common_test_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct EchoConfigAdapter;

    impl WorkerAdapter for EchoConfigAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<rewind_core::runner::WorkerCommand> {
            let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cp "$cfg" "$run_dir/captured_config.json"
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":0,"tid":"T0","kind":"EXTERNAL_IO","op":"socket.connect","loc":"app.py:5","res":"example.com:80","detail":""}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}
EOF
"#;
            Ok(rewind_core::runner::WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script.to_string()],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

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

    #[test]
    fn check_replay_and_fork_inherit_external_io_and_fault_inject_settings() {
        use crate::cli::{CliClockEpoch, CliGranularity, CliStrategy, PerturbationArgs};
        use rewind_core::schema::ClockEpoch;

        struct MockBackend;

        impl CliBackend for MockBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Python,
                    runtime_version: "3.12.0".to_string(),
                    target: "tests/test_net.py::test_fetch".to_string(),
                    target_kind: "pytest".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:test".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.perturbations.to_config(),
                    adapter: Box::new(EchoConfigAdapter),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(EchoConfigAdapter),
                    "pytest".to_string(),
                    "line".to_string(),
                ))
            }
        }

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        let backend = MockBackend;

        let check_args = CheckArgs {
            seeds: 1,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_preemptions: 2,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Sync,
            keep_passing: 1,
            jobs: Some(1),
            debug: false,
            store: Some(store_path.clone()),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: false,
            detect_external_io: true,
            fail_on_external_io: true,
            fault_inject: vec!["net-error".to_string(), "proc-latency".to_string()],
            all_deterministic: false,
            perturbations: PerturbationArgs {
                clock_chaos: true,
                clock_epoch: Some(CliClockEpoch::Midnight),
                listdir_shuffle: true,
                hermetic_fs: true,
                fail_on_unhermetic_fs: true,
                scrub_env: false,
                gc_chaos: true,
                test_order_seed: Some(77),
                check_state_leak: true,
                detect_subprocess: true,
                detect_lock_cycles: true,
                detect_races: true,
                check_resource_leaks: true,
                cancel_chaos: true,
                seed_entropy: true,
                spurious_wakeups: true,
                stale_reads: true,
                timeout_chaos: true,
                interrupt_chaos: true,
                collection_shuffle: true,
                check_static_mutation: true,
                detect_port_leaks: true,
                detect_check_then_act: true,
                detect_fragile_asserts: true,
                shuffle_classpath: true,
                step_cost_ns: None,
                sleep_jitter_pct: None,
                fail_on_unmanaged: false,
            },
            target: vec!["tests/test_net.py::test_fetch".to_string()],
        };
        assert_eq!(handle_check(&check_args, &backend).unwrap(), 0);

        let store = RunStore::new(store_path.clone());
        let runs = store.list_runs(None, None, 10).unwrap();
        assert_eq!(runs.len(), 1);
        let parent = &runs[0];
        assert!(parent.detect_external_io);
        assert!(parent.fail_on_external_io);
        assert_eq!(
            parent.fault_inject,
            vec!["net-error".to_string(), "proc-latency".to_string()]
        );
        let expected_perturbations = PerturbationConfig {
            clock_chaos: true,
            clock_epoch: Some(ClockEpoch::Midnight),
            listdir_shuffle: true,
            hermetic_fs: true,
            fail_on_unhermetic_fs: true,
            scrub_env: false,
            gc_chaos: true,
            test_order_seed: Some(77),
            check_state_leak: true,
            detect_subprocess: true,
            detect_lock_cycles: true,
            detect_races: true,
            check_resource_leaks: true,
            cancel_chaos: true,
            seed_entropy: true,
            spurious_wakeups: true,
            stale_reads: true,
            timeout_chaos: true,
            interrupt_chaos: true,
            collection_shuffle: true,
            check_static_mutation: true,
            detect_port_leaks: true,
            detect_check_then_act: true,
            detect_fragile_asserts: true,
            shuffle_classpath: true,
            step_cost_ns: None,
            sleep_jitter_pct: None,
            fail_on_unmanaged: false,
        };
        assert_eq!(parent.perturbations, expected_perturbations);

        let (_, parent_dir) = store.resolve_run(&parent.run_id).unwrap();
        let captured_cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(parent_dir.join("captured_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(captured_cfg["detectExternalIo"], true);
        assert_eq!(captured_cfg["failOnExternalIo"], true);
        assert_eq!(captured_cfg["virtualCpus"], 4);
        assert_eq!(captured_cfg["timezone"], "UTC");
        assert_eq!(captured_cfg["locale"], "ROOT");
        assert_eq!(
            captured_cfg["faultInject"],
            serde_json::json!(["net-error", "proc-latency"])
        );
        assert_eq!(captured_cfg["granularity"], "sync");
        assert_eq!(captured_cfg["clockChaos"], true);
        assert_eq!(captured_cfg["clockEpoch"], "midnight");
        assert_eq!(captured_cfg["clockEpochPreset"], "midnight");
        assert_eq!(captured_cfg["listdirShuffle"], true);
        assert_eq!(captured_cfg["hermeticFs"], true);
        assert_eq!(captured_cfg["failOnUnhermeticFs"], true);
        assert_eq!(captured_cfg["scrubEnv"], false);
        assert_eq!(captured_cfg["gcChaos"], true);
        assert_eq!(captured_cfg["testOrderSeed"], 77);
        assert_eq!(captured_cfg["checkStateLeak"], true);
        assert_eq!(captured_cfg["detectSubprocess"], true);
        assert_eq!(captured_cfg["detectLockCycles"], true);
        assert_eq!(captured_cfg["detectRaces"], true);
        assert_eq!(captured_cfg["checkResourceLeaks"], true);
        assert_eq!(captured_cfg["cancelChaos"], true);
        assert_eq!(captured_cfg["seedEntropy"], true);
        assert_eq!(captured_cfg["spuriousWakeups"], true);
        assert_eq!(captured_cfg["staleReads"], true);
        assert_eq!(captured_cfg["timeoutChaos"], true);
        assert_eq!(captured_cfg["interruptChaos"], true);

        // Replay inherits the exact same opt-in settings from parent RunRecord.
        let replay_args = ReplayArgs {
            run_id: parent.run_id.clone(),
            store: Some(store_path.clone()),
            debug: false,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            json: false,
        };
        assert_eq!(handle_replay(&replay_args, &backend).unwrap(), 0);

        // Fork inherits the exact same opt-in settings from parent RunRecord.
        let fork_args = ForkArgs {
            run_id: parent.run_id.clone(),
            step_pos: Some(0),
            from_flag: None,
            seed: Some(1),
            strategy: None,
            depth: None,
            max_steps: None,
            timeout_virtual: None,
            wall_timeout: None,
            granularity: None,
            debug: false,
            store: Some(store_path.clone()),
            json: false,
        };
        assert_eq!(handle_fork(&fork_args, &backend).unwrap(), 0);

        let all_runs = store.list_runs(None, None, 10).unwrap();
        assert_eq!(all_runs.len(), 3);
        for rec in &all_runs {
            assert!(rec.detect_external_io);
            assert!(rec.fail_on_external_io);
            assert_eq!(
                rec.fault_inject,
                vec!["net-error".to_string(), "proc-latency".to_string()]
            );
            assert_eq!(rec.granularity, "sync");
            assert_eq!(rec.perturbations, expected_perturbations);
            let (_, rdir) = store.resolve_run(&rec.run_id).unwrap();
            let rcfg: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(rdir.join("captured_config.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(rcfg["clockChaos"], true);
            assert_eq!(rcfg["clockEpoch"], "midnight");
            assert_eq!(rcfg["clockEpochPreset"], "midnight");
            assert_eq!(rcfg["testOrderSeed"], 77);
            assert_eq!(rcfg["spuriousWakeups"], true);
            assert_eq!(rcfg["staleReads"], true);
            assert_eq!(rcfg["timeoutChaos"], true);
            assert_eq!(rcfg["interruptChaos"], true);
        }
    }

    #[test]
    fn events_and_ls_exit_cleanly_on_broken_pipe() {
        struct BrokenPipeAfter {
            remaining_bytes: usize,
            writes: usize,
        }
        impl Write for BrokenPipeAfter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                if self.remaining_bytes == 0 {
                    return Err(std::io::Error::from(ErrorKind::BrokenPipe));
                }
                let n = buf.len().min(self.remaining_bytes);
                self.remaining_bytes -= n;
                if n == 0 {
                    Err(std::io::Error::from(ErrorKind::BrokenPipe))
                } else {
                    Ok(n)
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::from(ErrorKind::BrokenPipe))
            }
        }

        let events = vec![
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::RunStart,
                op: "start".to_string(),
                loc: String::new(),
                res: String::new(),
                detail: "ok".to_string(),
            },
            CanonicalEvent {
                step: 1,
                t: 10,
                tid: "T1".to_string(),
                kind: EventKind::SyncAcquire,
                op: "lock".to_string(),
                loc: "App.java:12".to_string(),
                res: "M1".to_string(),
                detail: String::new(),
            },
        ];

        let mut writer = BrokenPipeAfter {
            remaining_bytes: 16,
            writes: 0,
        };
        write_events_output(&events, false, &mut writer).unwrap();
        write_events_output(&events, true, &mut writer).unwrap();

        let rec = RunRecord {
            format_version: 1,
            run_id: "run001".to_string(),
            parent_run_id: None,
            fork_from_step: None,
            runtime: RuntimeKind::Jvm,
            runtime_version: "17".to_string(),
            target: "SampleTest".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            exit_code: 0,
            steps: 10,
            virtual_time_ns: 100,
            status: RunStatus::Pass,
            failure: None,
            event_count: 2,
            event_hash: "sha256:abc".to_string(),
            inputs_hash: "sha256:def".to_string(),
            command: vec![],
            started_at_utc: "2026-01-01T00:00:00Z".to_string(),
            duration_ms: 5,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: vec![],
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            perturbations: PerturbationConfig::default(),
        };
        let mut ls_writer = BrokenPipeAfter {
            remaining_bytes: 20,
            writes: 0,
        };
        write_ls_output(std::slice::from_ref(&rec), Path::new("/tmp/runs"), false, &mut ls_writer).unwrap();
        write_ls_output(&[], Path::new("/tmp/runs"), false, &mut ls_writer).unwrap();

        let mut fail_rec = rec.clone();
        fail_rec.run_id = "fail001".to_string();
        fail_rec.status = RunStatus::Fail;
        fail_rec.exit_code = 1;
        fail_rec.failure = Some(rewind_core::schema::FailureInfo {
            kind: "assertion_failed".to_string(),
            message: "expected 1".to_string(),
            step: Some(2),
            thread: Some("T0".to_string()),
            location: None,
            deadlock: None,
            divergence: Some(rewind_core::schema::DivergenceInfo {
                step: 2,
                expected: "a".to_string(),
                actual: "b".to_string(),
            }),
        });
        let batch = CheckBatchResult {
            records: vec![rec.clone(), fail_rec.clone()],
            retained_passing: vec![rec.clone()],
            failed_runs: vec![fail_rec.clone()],
        };
        let mut check_text_writer = BrokenPipeAfter {
            remaining_bytes: 24,
            writes: 0,
        };
        write_check_output(
            &batch,
            None,
            None,
            None,
            None,
            "rewindjvm",
            false,
            &mut check_text_writer,
        )
        .unwrap();
        let mut check_json_writer = BrokenPipeAfter {
            remaining_bytes: 24,
            writes: 0,
        };
        write_check_output(
            &batch,
            None,
            None,
            None,
            None,
            "rewindjvm",
            true,
            &mut check_json_writer,
        )
        .unwrap();

        let mut replay_writer = BrokenPipeAfter {
            remaining_bytes: 16,
            writes: 0,
        };
        write_replay_output("run001", Some(true), &rec, true, false, &mut replay_writer).unwrap();
        write_replay_output("run001", Some(true), &rec, true, true, &mut replay_writer).unwrap();
        let mut div_rec = fail_rec.clone();
        div_rec.status = RunStatus::Divergence;
        write_replay_output("run001", Some(true), &div_rec, false, false, &mut replay_writer).unwrap();

        let mut fork_writer = BrokenPipeAfter {
            remaining_bytes: 16,
            writes: 0,
        };
        write_fork_output("run001", 2, &fail_rec, false, &mut fork_writer).unwrap();
        write_fork_output("run001", 2, &fail_rec, true, &mut fork_writer).unwrap();
    }

    #[test]
    fn fork_preserves_conflict_strategy_from_parent() {
        use crate::cli::CliGranularity;
        use rewind_core::runner::WorkerCommand;
        use std::path::{Path, PathBuf};

        struct DummyAdapter;
        impl WorkerAdapter for DummyAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"failure":null}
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

        struct DummyBackend;
        impl CliBackend for DummyBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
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
                Ok((Box::new(DummyAdapter), "pytest".to_string(), "line".to_string()))
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "rewind_fork_conflict_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = RunStore::new(dir.join("runs"));
        for (idx, parent_strategy) in [
            StrategyKind::Conflict,
            StrategyKind::Starve,
            StrategyKind::Exhaustive,
            StrategyKind::Guided,
        ]
        .into_iter()
        .enumerate()
        {
            let (parent_id, parent_dir) = store
                .allocate_run_dir(&format!("parent{idx:02}"))
                .unwrap();
            let parent = RunRecord {
                format_version: 1,
                run_id: parent_id.clone(),
                runtime: RuntimeKind::Python,
                runtime_version: "3.12.0".to_string(),
                target: "t.py::test_fn".to_string(),
                command: vec![],
                inputs_hash: "sha256:00".to_string(),
                strategy: parent_strategy,
                seed: 0,
                depth: 3,
                max_steps: 100,
                timeout_virtual_ns: 1_000_000_000,
                parent_run_id: None,
                fork_from_step: None,
                status: RunStatus::Pass,
                exit_code: 0,
                steps: 0,
                virtual_time_ns: 0,
                event_count: 1,
                event_hash: "sha256:11".to_string(),
                failure: None,
                started_at_utc: "2026-12-09T00:00:00Z".to_string(),
                duration_ms: 1,
                detect_external_io: false,
                fail_on_external_io: false,
                fault_inject: vec![],
                granularity: "full".to_string(),
                virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                timezone: DEFAULT_TIMEZONE.to_string(),
                locale: DEFAULT_LOCALE.to_string(),
                replayable: Some(true),
                perturbations: PerturbationConfig::default(),
            };
            store.write_run_record(&parent_dir, &parent).unwrap();
            std::fs::write(
                parent_dir.join("events.jsonl"),
                "{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"ok\"}\n",
            )
            .unwrap();

            let fork_args = ForkArgs {
                run_id: parent_id,
                step_pos: Some(0),
                from_flag: None,
                seed: Some(1),
                strategy: None,
                depth: None,
                max_steps: None,
                timeout_virtual: None,
                wall_timeout: None,
                granularity: Some(CliGranularity::Full),
                debug: false,
                store: Some(PathBuf::from(store.root())),
                json: false,
            };
            let outcome = execute_fork_with_backend(
                &fork_args,
                &DummyBackend,
                &store,
                &parent,
                parent_dir,
                0,
            )
            .unwrap();
            assert_eq!(outcome.run.strategy, parent_strategy);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_deterministic_and_strategy_all_wire_portfolio_flags_and_inputs_hash() {
        use crate::cli::{CliClockEpoch, CliGranularity, CliStrategy, PerturbationArgs};
        use rewind_core::hash::sha256_hex;
        use rewind_core::schema::ClockEpoch;

        struct HashBackend;
        impl CliBackend for HashBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                let perturbations = args.resolved_perturbations();
                let encoded = serde_json::to_vec(&perturbations)?;
                let inputs_hash = format!("sha256:{}", sha256_hex(&encoded));
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Python,
                    runtime_version: "3.12.0".to_string(),
                    target: "tests/test_det.py::test_fn".to_string(),
                    target_kind: "pytest".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash,
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations,
                    adapter: Box::new(EchoConfigAdapter),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(EchoConfigAdapter),
                    "pytest".to_string(),
                    "line".to_string(),
                ))
            }
        }

        let base_args = |strategy: CliStrategy, all_deterministic: bool, store_path: PathBuf| CheckArgs {
            seeds: 6,
            seed: 0,
            strategy,
            depth: 3,
            max_preemptions: 2,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Full,
            keep_passing: 6,
            jobs: Some(1),
            debug: false,
            store: Some(store_path),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: false,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            all_deterministic,
            perturbations: PerturbationArgs::default(),
            target: vec!["tests/test_det.py::test_fn".to_string()],
        };

        // 1. `--all-deterministic` enables exact 6 zero-false-positive flags, leaves adversarial false,
        //    preserves extra flags, runs portfolio, and updates inputsHash.
        let dir_det = TempDir::new();
        let mut det_args = base_args(CliStrategy::Pct, true, dir_det.path().join("runs"));
        det_args.perturbations.clock_epoch = Some(CliClockEpoch::Midnight);
        let outcome_det = execute_check_with_backend(&det_args, &HashBackend).unwrap();
        assert_eq!(outcome_det.batch.records.len(), 6);
        let strategies: Vec<StrategyKind> =
            outcome_det.batch.records.iter().map(|r| r.strategy).collect();
        assert_eq!(
            strategies,
            vec![
                StrategyKind::Pct,
                StrategyKind::Wakeup,
                StrategyKind::PctSync,
                StrategyKind::Conflict,
                StrategyKind::Starve,
                StrategyKind::Pct,
            ]
        );
        let p = &outcome_det.batch.records[0].perturbations;
        assert!(p.spurious_wakeups);
        assert!(p.stale_reads);
        assert!(p.listdir_shuffle);
        assert!(p.detect_lock_cycles);
        assert!(p.detect_races);
        assert!(p.check_state_leak);
        assert!(p.collection_shuffle);
        assert!(p.check_static_mutation);
        assert!(p.detect_port_leaks);
        assert!(p.detect_check_then_act);
        assert_eq!(p.clock_epoch, Some(ClockEpoch::Midnight));
        // Opt-in and adversarial flags must remain false/empty.
        assert!(!p.detect_fragile_asserts);
        assert!(!p.shuffle_classpath);
        assert!(!p.timeout_chaos);
        assert!(!p.interrupt_chaos);
        assert!(!p.cancel_chaos);
        assert!(!p.clock_chaos);
        assert!(!p.scrub_env);
        assert!(!p.gc_chaos);
        assert!(!p.hermetic_fs);
        assert!(!p.fail_on_unhermetic_fs);
        assert!(!p.detect_subprocess);
        assert!(!p.check_resource_leaks);
        assert!(!p.seed_entropy);
        assert!(outcome_det.batch.records[0].fault_inject.is_empty());

        // Compare inputsHash against baseline without `--all-deterministic`.
        let dir_plain = TempDir::new();
        let plain_args = base_args(CliStrategy::Pct, false, dir_plain.path().join("runs"));
        let outcome_plain = execute_check_with_backend(&plain_args, &HashBackend).unwrap();
        assert_ne!(
            outcome_det.batch.records[0].inputs_hash,
            outcome_plain.batch.records[0].inputs_hash
        );

        // 2. `--all-deterministic --strategy starve` uses single strategy while still setting the 6 flags.
        let dir_single = TempDir::new();
        let single_args = base_args(CliStrategy::Starve, true, dir_single.path().join("runs"));
        let outcome_single = execute_check_with_backend(&single_args, &HashBackend).unwrap();
        assert!(outcome_single
            .batch
            .records
            .iter()
            .all(|r| r.strategy == StrategyKind::Starve && r.perturbations.detect_races));

        // 3. `--strategy all` runs portfolio without forcing extra perturbation flags.
        let dir_all = TempDir::new();
        let all_args = base_args(CliStrategy::All, false, dir_all.path().join("runs"));
        let outcome_all = execute_check_with_backend(&all_args, &HashBackend).unwrap();
        let all_strategies: Vec<StrategyKind> =
            outcome_all.batch.records.iter().map(|r| r.strategy).collect();
        assert_eq!(
            all_strategies,
            vec![
                StrategyKind::Pct,
                StrategyKind::Wakeup,
                StrategyKind::PctSync,
                StrategyKind::Conflict,
                StrategyKind::Starve,
                StrategyKind::Pct,
            ]
        );
        assert_eq!(
            outcome_all.batch.records[0].perturbations,
            PerturbationConfig::default()
        );
        assert_eq!(
            outcome_all.batch.records[0].inputs_hash,
            outcome_plain.batch.records[0].inputs_hash
        );
    }

    #[test]
    fn check_no_cache_flag_bypasses_result_cache() {
        use crate::cli::{CliGranularity, CliStrategy, PerturbationArgs};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct CountingAdapter {
            invocations: Arc<AtomicUsize>,
        }

        impl WorkerAdapter for CountingAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<rewind_core::runner::WorkerCommand> {
                self.invocations.fetch_add(1, Ordering::SeqCst);
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":1,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":1,"failure":null}
EOF
"#;
                Ok(rewind_core::runner::WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct CountingBackend {
            invocations: Arc<AtomicUsize>,
        }

        impl CliBackend for CountingBackend {
            fn tool_name(&self) -> &'static str {
                "rewindpy"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Python,
                    runtime_version: "3.12.0".to_string(),
                    target: "tests/test_cache.py::test_fn".to_string(),
                    target_kind: "pytest".to_string(),
                    preempt_on: "line".to_string(),
                    inputs_hash: "sha256:cache_test".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.resolved_perturbations(),
                    adapter: Box::new(CountingAdapter {
                        invocations: Arc::clone(&self.invocations),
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

        let dir = TempDir::new();
        let store_path = dir.path().join("runs");
        let invocations = Arc::new(AtomicUsize::new(0));
        let backend = CountingBackend {
            invocations: Arc::clone(&invocations),
        };

        let make_args = |no_cache: bool| CheckArgs {
            seeds: 1,
            seed: 0,
            strategy: CliStrategy::Pct,
            depth: 3,
            max_preemptions: 2,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Full,
            keep_passing: 1,
            jobs: Some(1),
            debug: false,
            store: Some(store_path.clone()),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            all_deterministic: false,
            perturbations: PerturbationArgs::default(),
            target: vec!["tests/test_cache.py::test_fn".to_string()],
        };

        // First run populates the cache (1 worker invocation).
        let first = execute_check_with_backend(&make_args(false), &backend).unwrap();
        assert_eq!(first.batch.records.len(), 1);
        assert_eq!(invocations.load(Ordering::SeqCst), 1);

        // Second run with caching enabled hits the cache (0 new worker invocations).
        let second = execute_check_with_backend(&make_args(false), &backend).unwrap();
        assert_eq!(second.batch.records.len(), 1);
        assert_eq!(invocations.load(Ordering::SeqCst), 1);

        // Third run with `--no-cache` bypasses the cache (worker runs again).
        let third = execute_check_with_backend(&make_args(true), &backend).unwrap();
        assert_eq!(third.batch.records.len(), 1);
        assert_eq!(invocations.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn check_exhaustive_guided_and_clustering_wire_outcome_and_summaries() {
        use crate::cli::{CliGranularity, CliStrategy, PerturbationArgs};

        struct OrderingAdapter;
        impl WorkerAdapter for OrderingAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<rewind_core::runner::WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")
if [ $((seed % 2)) -eq 0 ]; then
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":1,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Counter.java:10","res":"count","detail":""}
{"step":2,"t":2,"tid":"T2","kind":"MEM_READ","op":"read","loc":"Counter.java:20","res":"count","detail":""}
{"step":3,"t":3,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":"ok"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":3,"virtualTimeNs":3,"failure":null}
EOF
else
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":1,"tid":"T2","kind":"MEM_READ","op":"read","loc":"Counter.java:20","res":"count","detail":""}
{"step":2,"t":2,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"Counter.java:10","res":"count","detail":""}
{"step":3,"t":3,"tid":"T0","kind":"RUN_END","op":"end","loc":"","res":"","detail":"fail"}
EOF
cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":3,"virtualTimeNs":3,"failure":{"kind":"assertion_failed","message":"java.lang.AssertionError: lost update\n\tat CounterTest.test(CounterTest.java:42)","step":3,"thread":"T0"}}
EOF
fi
"#;
                Ok(rewind_core::runner::WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        struct OrderingBackend;
        impl CliBackend for OrderingBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }

            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Jvm,
                    runtime_version: "21".to_string(),
                    target: "CounterTest".to_string(),
                    target_kind: "junit".to_string(),
                    preempt_on: "sync".to_string(),
                    inputs_hash: "sha256:ordering".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.resolved_perturbations(),
                    adapter: Box::new(OrderingAdapter),
                })
            }

            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                Ok((
                    Box::new(OrderingAdapter),
                    "junit".to_string(),
                    "sync".to_string(),
                ))
            }
        }

        let make_args = |strategy: CliStrategy, seeds: u64, max_preemptions: u32, store: PathBuf| CheckArgs {
            seeds,
            seed: 0,
            strategy,
            depth: 3,
            max_preemptions,
            max_steps: 100,
            timeout_virtual: "10s".to_string(),
            wall_timeout: None,
            granularity: CliGranularity::Full,
            keep_passing: 4,
            jobs: Some(1),
            debug: false,
            store: Some(store),
            json: false,
            junit_xml: None,
            no_analyze: true,
            no_cache: true,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            all_deterministic: false,
            perturbations: PerturbationArgs::default(),
            target: vec!["CounterTest".to_string()],
        };

        // 1. Exhaustive strategy with `--max-preemptions 1` on a passing target.
        struct PassingBackend;
        impl CliBackend for PassingBackend {
            fn tool_name(&self) -> &'static str {
                "rewindjvm"
            }
            fn resolve_for_check(
                &self,
                args: &CheckArgs,
                _timeout_virtual_ns: u64,
            ) -> Result<ResolvedRunContext> {
                Ok(ResolvedRunContext {
                    runtime: RuntimeKind::Jvm,
                    runtime_version: "21".to_string(),
                    target: "CounterPassTest".to_string(),
                    target_kind: "junit".to_string(),
                    preempt_on: "sync".to_string(),
                    inputs_hash: "sha256:passing".to_string(),
                    virtual_cpus: DEFAULT_VIRTUAL_CPUS,
                    timezone: DEFAULT_TIMEZONE.to_string(),
                    locale: DEFAULT_LOCALE.to_string(),
                    perturbations: args.resolved_perturbations(),
                    adapter: Box::new(EchoConfigAdapter),
                })
            }
            fn resolve_for_existing(
                &self,
                _record: &RunRecord,
            ) -> Result<(Box<dyn WorkerAdapter>, String, String)> {
                unreachable!()
            }
        }

        let dir_ex = TempDir::new();
        let ex_args = make_args(CliStrategy::Exhaustive, 4, 1, dir_ex.path().join("runs"));
        let ex_outcome = execute_check_with_backend(&ex_args, &PassingBackend).unwrap();
        let ex_report = ex_outcome.exhaustive.as_ref().expect("exhaustive report");
        assert_eq!(ex_report.max_preemptions, 1);
        assert!(ex_report.explored >= 1);
        assert!(ex_report.exhaustive_proven);
        assert!(ex_outcome.guided.is_none());
        assert!(ex_outcome.clustering.is_none());

        let mut ex_text = Vec::new();
        write_check_output(
            &ex_outcome.batch,
            ex_outcome.analysis.as_ref(),
            ex_outcome.exhaustive.as_ref(),
            ex_outcome.guided.as_ref(),
            ex_outcome.clustering.as_ref(),
            "rewindjvm",
            false,
            &mut ex_text,
        )
        .unwrap();
        let ex_text_str = String::from_utf8(ex_text).unwrap();
        assert!(ex_text_str.contains("exhaustive (max_preemptions=1):"));
        assert!(ex_text_str.contains("explored="));
        assert!(ex_text_str.contains("pruned_equivalent="));
        assert!(ex_text_str.contains("pruned_bound="));
        assert!(ex_text_str.contains("exhaustive_proven=true"));

        let mut ex_json = Vec::new();
        write_check_output(
            &ex_outcome.batch,
            ex_outcome.analysis.as_ref(),
            ex_outcome.exhaustive.as_ref(),
            ex_outcome.guided.as_ref(),
            ex_outcome.clustering.as_ref(),
            "rewindjvm",
            true,
            &mut ex_json,
        )
        .unwrap();
        let ex_parsed: serde_json::Value = serde_json::from_slice(&ex_json).unwrap();
        assert_eq!(ex_parsed["exhaustive"]["maxPreemptions"], 1);
        assert!(ex_parsed.get("guided").is_none());
        assert!(ex_parsed.get("clustering").is_none());

        // 2. Guided strategy.
        let dir_gd = TempDir::new();
        let gd_args = make_args(CliStrategy::Guided, 4, 2, dir_gd.path().join("runs"));
        let gd_outcome = execute_check_with_backend(&gd_args, &OrderingBackend).unwrap();
        let gd_report = gd_outcome.guided.as_ref().expect("guided report");
        assert!(gd_report.unique_edges >= 1);
        assert!(gd_report.corpus_size >= 1);
        assert!(gd_outcome.exhaustive.is_none());

        let mut gd_text = Vec::new();
        write_check_output(
            &gd_outcome.batch,
            gd_outcome.analysis.as_ref(),
            gd_outcome.exhaustive.as_ref(),
            gd_outcome.guided.as_ref(),
            gd_outcome.clustering.as_ref(),
            "rewindjvm",
            false,
            &mut gd_text,
        )
        .unwrap();
        let gd_text_str = String::from_utf8(gd_text).unwrap();
        assert!(gd_text_str.contains("guided: unique_causal_edges="));
        assert!(gd_text_str.contains("corpus_size="));

        // 3. Failure clustering and top ordering predicate summary.
        let dir_cl = TempDir::new();
        let cl_args = make_args(CliStrategy::Pct, 4, 2, dir_cl.path().join("runs"));
        let cl_outcome = execute_check_with_backend(&cl_args, &OrderingBackend).unwrap();
        assert_eq!(cl_outcome.batch.failed_runs.len(), 2);
        let cl_report = cl_outcome.clustering.as_ref().expect("cluster report");
        assert_eq!(cl_report.distinct_bugs, 1);
        assert_eq!(cl_report.failing_runs, 2);
        assert_eq!(cl_report.summary, "1 distinct bugs across 2 failing seeds");
        assert!(!cl_report.ordering_predicates.is_empty());

        let mut cl_text = Vec::new();
        write_check_output(
            &cl_outcome.batch,
            cl_outcome.analysis.as_ref(),
            cl_outcome.exhaustive.as_ref(),
            cl_outcome.guided.as_ref(),
            cl_outcome.clustering.as_ref(),
            "rewindjvm",
            false,
            &mut cl_text,
        )
        .unwrap();
        let cl_text_str = String::from_utf8(cl_text).unwrap();
        assert!(cl_text_str.contains("1 distinct bugs across 2 failing seeds"));
        assert!(cl_text_str.contains("top ordering predicate:"));

        let mut cl_json = Vec::new();
        write_check_output(
            &cl_outcome.batch,
            cl_outcome.analysis.as_ref(),
            cl_outcome.exhaustive.as_ref(),
            cl_outcome.guided.as_ref(),
            cl_outcome.clustering.as_ref(),
            "rewindjvm",
            true,
            &mut cl_json,
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&cl_json).unwrap();
        assert_eq!(
            parsed["clustering"]["summary"],
            "1 distinct bugs across 2 failing seeds"
        );
        assert!(parsed.get("exhaustive").is_none());
        assert!(parsed.get("guided").is_none());
    }

    #[test]
    fn check_and_replay_outputs_include_distinct_schedules_and_non_replayable_notes() {
        let mut rec1 = RunRecord {
            format_version: 1,
            run_id: "r1".to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "T".to_string(),
            command: vec![],
            inputs_hash: "sha256:in".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 5,
            virtual_time_ns: 0,
            event_count: 5,
            event_hash: "sha256:h1".to_string(),
            failure: None,
            started_at_utc: "2026-12-10T00:00:00Z".to_string(),
            duration_ms: 1,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: vec![],
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            replayable: Some(true),
            perturbations: PerturbationConfig::default(),
        };
        let mut rec2 = rec1.clone();
        rec2.run_id = "r2".to_string();
        rec2.seed = 1;
        // Same event_hash as rec1 => still 1 distinct schedule so far.
        let mut rec3 = rec1.clone();
        rec3.run_id = "r3".to_string();
        rec3.seed = 2;
        rec3.status = RunStatus::Fail;
        rec3.event_hash = "sha256:h2".to_string();
        rec3.replayable = Some(false);

        let batch = CheckBatchResult {
            records: vec![rec1.clone(), rec2, rec3.clone()],
            retained_passing: vec![rec1.clone()],
            failed_runs: vec![rec3.clone()],
        };
        assert_eq!(count_distinct_schedules(&batch.records), 2);

        let mut text_buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindjvm", false, &mut text_buf)
            .unwrap();
        let text = String::from_utf8(text_buf).unwrap();
        assert!(text.contains("3 schedules (2 distinct): 2 passed, 1 failed"), "text: {text}");
        assert!(text.contains("(non-replayable: unmanaged block)"), "text: {text}");

        let mut json_buf = Vec::new();
        write_check_output(&batch, None, None, None, None, "rewindjvm", true, &mut json_buf)
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(val["totalSchedules"], 3);
        assert_eq!(val["distinctSchedules"], 2);

        let mut replay_buf = Vec::new();
        rec1.replayable = Some(false);
        write_replay_output("r1", Some(false), &rec1, true, false, &mut replay_buf).unwrap();
        let replay_txt = String::from_utf8(replay_buf).unwrap();
        assert!(replay_txt.contains("(non-replayable: unmanaged block)"), "replay: {replay_txt}");
    }
}
