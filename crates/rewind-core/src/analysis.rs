use crate::events::find_schedule_divergence;
use crate::prng::derive_seed;
use crate::runner::{
    create_warm_pool_with_options, execute_run_with_optional_warm_pool, keep_probes_enabled,
    RunMode, RunRequest, WorkerAdapter,
};
use crate::schema::{
    classify_outcome, CanonicalEvent, EventKind, OutcomeClass, RunRecord, RunStatus, StrategyKind,
};
use crate::store::RunStore;
use anyhow::Result;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

const SEARCH_SAMPLES: usize = 8;
const CONFIRM_LO_SAMPLES: usize = 24;
const CONFIRM_HI_SAMPLES: usize = 24;

/// Upper bound on failure probability given `n` consecutive zero-failure runs at confidence level `confidence` in `(0, 1)`.
pub fn zero_failure_confidence_upper_bound(n: usize, confidence: f64) -> Option<f64> {
    if n == 0 || !confidence.is_finite() || confidence <= 0.0 || confidence >= 1.0 {
        return None;
    }
    Some(1.0 - (1.0 - confidence).powf(1.0 / n as f64))
}

/// Recommended verification seed count to observe at least one failure at `confidence` given
/// an observed pre-fix failure rate `pre_fix_hits / pre_fix_total`, floored at `200`.
pub fn recommended_verify_seeds(
    pre_fix_hits: usize,
    pre_fix_total: usize,
    confidence: f64,
) -> u64 {
    if pre_fix_hits == 0
        || pre_fix_total == 0
        || !confidence.is_finite()
        || confidence <= 0.0
        || confidence >= 1.0
    {
        return 200;
    }
    if pre_fix_hits >= pre_fix_total {
        return 200;
    }
    let p_hat = pre_fix_hits as f64 / pre_fix_total as f64;
    let raw = (1.0 - confidence).ln() / (1.0 - p_hat).ln();
    if !raw.is_finite() || raw <= 0.0 {
        return 200;
    }
    (raw.ceil().min(u64::MAX as f64) as u64).max(200)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FirstDivergenceReport {
    pub passing_run_id: String,
    pub step: u64,
    pub expected: String,
    pub actual: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisResult {
    pub failing_run_id: String,
    pub deciding_step: Option<u64>,
    pub deciding_range: Option<(u64, u64)>,
    pub deciding_event: Option<CanonicalEvent>,
    pub passing_fork_run_id: Option<String>,
    pub passing_fork_step: Option<u64>,
    pub first_divergence: Option<FirstDivergenceReport>,
    pub samples_executed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence_warning: Option<String>,
}

fn has_meaningful_target_events(failing_events: &[CanonicalEvent]) -> bool {
    failing_events.iter().any(|ev| {
        !matches!(ev.kind, EventKind::RunStart | EventKind::RunEnd) && ev.op != "TARGET_START"
    })
}

/// Returns `true` when `failing_run` failed due to a setup/init blocker, incomplete
/// target execution, non-target outcome, or recorded 0 steps without meaningful target events.
pub fn is_blocker_or_non_target_run(
    failing_run: &RunRecord,
    failing_events: &[CanonicalEvent],
) -> bool {
    // Shared eligibility rule: a scheduler deadlock / virtual-time timeout inside the target is
    // the canonical schedule-dependent failure (its `validCompletion=false` + `firstBlocker` echo
    // does not suppress bisection); step-budget stops, blockers, non-replayable and unmanaged runs
    // are not evidence.
    crate::schema::evidence_eligibility(failing_run) != Ok(crate::schema::EvidenceKind::Failure)
        || (failing_run.steps == 0 && !has_meaningful_target_events(failing_events))
}

fn format_blocker_or_non_target_warning(
    failing_run: &RunRecord,
    failing_events: &[CanonicalEvent],
) -> String {
    if let Some(ref blocker) = failing_run.first_blocker {
        let mut parts = Vec::new();
        if !blocker.phase.trim().is_empty() {
            parts.push(format!("phase={}", blocker.phase));
        }
        if let Some(ref cls) = blocker
            .class_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("class={cls}"));
        }
        if let Some(ref exc) = blocker
            .exception_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("exception={exc}"));
        }
        if !blocker.message.trim().is_empty() {
            parts.push(format!("message={}", blocker.message));
        }
        let detail = if parts.is_empty() {
            "blocker reported".to_string()
        } else {
            parts.join(", ")
        };
        return format!(
            "Run '{}' encountered a blocker/setup/init failure ({detail}); skipping fork bisection and omitting synthetic decidingStep.",
            failing_run.run_id
        );
    }
    if failing_run.valid_completion == Some(false) || failing_run.target_entry == Some(false) {
        return format!(
            "Run '{}' did not complete target execution validly (targetEntry={:?}, validCompletion={:?}); skipping fork bisection and omitting synthetic decidingStep.",
            failing_run.run_id, failing_run.target_entry, failing_run.valid_completion
        );
    }
    let outcome = classify_outcome(failing_run);
    if outcome != OutcomeClass::TargetFailure {
        return format!(
            "Run '{}' ended with non-target outcome '{}' (status={}); skipping fork bisection and omitting synthetic decidingStep.",
            failing_run.run_id, outcome, failing_run.status
        );
    }
    if let Err(reason) = crate::schema::evidence_eligibility(failing_run) {
        return format!(
            "Run '{}' is not eligible as failure evidence ({reason}); skipping fork bisection and omitting synthetic decidingStep.",
            failing_run.run_id
        );
    }
    if failing_run.steps == 0 && !has_meaningful_target_events(failing_events) {
        return format!(
            "Run '{}' recorded 0 steps with no meaningful target events beyond RUN_START/TARGET_START; skipping fork bisection and omitting synthetic decidingStep.",
            failing_run.run_id
        );
    }
    format!(
        "Run '{}' is a non-target or incomplete run; skipping fork bisection and omitting synthetic decidingStep.",
        failing_run.run_id
    )
}

fn compute_confidence_warning(
    failing_run: &RunRecord,
    has_events: bool,
    failing_events: &[CanonicalEvent],
    deciding_step: Option<u64>,
    deciding_range: Option<(u64, u64)>,
    divergence_aborted: bool,
    samples_executed: usize,
) -> Option<String> {
    if !failing_run.is_replayable() || failing_run.unmanaged_threads_observed.unwrap_or(0) > 0 {
        return Some(format!(
            "Run '{}' is non-replayable or observed {} unmanaged thread(s); schedule attribution may be incomplete.",
            failing_run.run_id,
            failing_run.unmanaged_threads_observed.unwrap_or(0)
        ));
    }
    if !has_events {
        return Some(format!(
            "Run '{}' did not record events.jsonl; no schedule points available for bisection.",
            failing_run.run_id
        ));
    }
    if failing_run.steps == 0 {
        return Some(format!(
            "Run '{}' recorded 0 steps; no schedule points available for bisection.",
            failing_run.run_id
        ));
    }
    if divergence_aborted {
        return Some(format!(
            "Aborted fork binary search early after >= 3 probe replay divergences or invalid outcomes ({samples_executed} probe(s) executed); uncaptured non-determinism or harness/environment errors prevented reliable bisection."
        ));
    }
    if deciding_step == Some(0)
        && crate::runner::infer_concurrent_step_window(failing_events)
            .0
            .is_some()
    {
        return Some(
            "24/24 forks at step 0 failed despite multi-thread activity; bug may be deterministic or passing schedule rate < 12%."
                .to_string(),
        );
    }
    if deciding_step.is_none() {
        if let Some((lo, hi)) = deciding_range {
            return Some(format!(
                "Fork probes were non-monotonic around steps {lo}..={hi}; decidingRange is approximate."
            ));
        }
        return Some(
            "No passing schedule was observed across fork probes; bug may be deterministic or passing rate too low to isolate decidingStep."
                .to_string(),
        );
    }
    None
}

fn probe_matches_target_failure(baseline: &RunRecord, probe: &RunRecord) -> bool {
    if classify_outcome(probe) != OutcomeClass::TargetFailure {
        return false;
    }
    if baseline.status.is_test_failure() && probe.status != baseline.status {
        return false;
    }
    crate::minimize::failure_signature_matches(baseline, probe)
}

#[derive(Clone, Debug)]
struct ProbeSummary {
    all_failed: bool,
    passing_runs: Vec<RunRecord>,
    total_samples: usize,
    confirmed_target_failures: usize,
    invalid_or_non_matching: usize,
    all_run_ids: Vec<String>,
}

struct ProbeCleanupGuard<'a> {
    store: &'a RunStore,
    run_ids: Vec<String>,
    keep_run_id: Option<String>,
    enabled: bool,
}

impl<'a> ProbeCleanupGuard<'a> {
    fn new(store: &'a RunStore, enabled: bool) -> Self {
        Self {
            store,
            run_ids: Vec::new(),
            keep_run_id: None,
            enabled,
        }
    }

    fn push(&mut self, run_id: String) {
        self.run_ids.push(run_id);
    }

    fn set_keep_run_id(&mut self, run_id: Option<String>) {
        self.keep_run_id = run_id;
    }

    fn cleanup_now(&mut self) {
        if !self.enabled {
            return;
        }
        for id in self.run_ids.drain(..) {
            if self.keep_run_id.as_deref() != Some(id.as_str()) {
                let _ = self.store.delete_run(&id);
            }
        }
    }
}

impl Drop for ProbeCleanupGuard<'_> {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

pub fn analyze_failure(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    failing_run: &RunRecord,
    failing_dir: &Path,
    extra_passing_runs: &[RunRecord],
    jobs: Option<usize>,
) -> Result<AnalysisResult> {
    if !failing_dir.join("events.jsonl").is_file() {
        let confidence_warning = if is_blocker_or_non_target_run(failing_run, &[]) {
            Some(format_blocker_or_non_target_warning(failing_run, &[]))
        } else {
            compute_confidence_warning(failing_run, false, &[], None, None, false, 0)
        };
        return Ok(AnalysisResult {
            failing_run_id: failing_run.run_id.clone(),
            deciding_step: None,
            deciding_range: None,
            deciding_event: None,
            passing_fork_run_id: None,
            passing_fork_step: None,
            first_divergence: None,
            samples_executed: 0,
            confidence_warning,
        });
    }
    let failing_events_arc = crate::runner::global_parent_events_cache()
        .get_or_load(&failing_dir.join("events.jsonl"))?;
    let failing_events: &[CanonicalEvent] = failing_events_arc.as_slice();
    if is_blocker_or_non_target_run(failing_run, failing_events) {
        let confidence_warning =
            Some(format_blocker_or_non_target_warning(failing_run, failing_events));
        return Ok(AnalysisResult {
            failing_run_id: failing_run.run_id.clone(),
            deciding_step: None,
            deciding_range: None,
            deciding_event: None,
            passing_fork_run_id: None,
            passing_fork_step: None,
            first_divergence: None,
            samples_executed: 0,
            confidence_warning,
        });
    }
    let n_steps = failing_run.steps;

    let effective_jobs = jobs
        .filter(|&j| j > 0)
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        })
        .max(1);
    let pool = if effective_jobs > 1 {
        Some(
            rayon::ThreadPoolBuilder::new()
                .num_threads(effective_jobs)
                .build()?,
        )
    } else {
        None
    };

    let warm_pool = create_warm_pool_with_options(
        adapter,
        template_req,
        SEARCH_SAMPLES,
        Some(effective_jobs),
        template_req.no_warm_pool,
        false,
    )?;
    let warm_run_seq = AtomicUsize::new(0);

    let mut samples_executed = 0usize;
    let mut passing_candidates: Vec<RunRecord> = Vec::new();
    let mut probe_cache: HashMap<u64, ProbeSummary> = HashMap::new();
    let mut probe_cleanup =
        ProbeCleanupGuard::new(store, !template_req.debug && !keep_probes_enabled());
    let mut consecutive_divergences = 0usize;
    let mut invalid_probes = 0usize;
    let divergence_aborted = std::cell::Cell::new(false);

    let mut run_probe = |step: u64, target_samples: usize| -> Result<ProbeSummary> {
        if divergence_aborted.get() {
            return Ok(ProbeSummary {
                all_failed: false,
                passing_runs: Vec::new(),
                total_samples: 0,
                confirmed_target_failures: 0,
                invalid_or_non_matching: 0,
                all_run_ids: Vec::new(),
            });
        }
        let existing = probe_cache.get(&step).cloned();
        let already = existing.as_ref().map(|p| p.total_samples).unwrap_or(0);
        let mut passing_runs = existing
            .as_ref()
            .map(|p| p.passing_runs.clone())
            .unwrap_or_default();
        let mut all_run_ids = existing
            .as_ref()
            .map(|p| p.all_run_ids.clone())
            .unwrap_or_default();
        let mut all_failed = existing.as_ref().map(|p| p.all_failed).unwrap_or(true);
        let mut confirmed_target_failures = existing
            .as_ref()
            .map(|p| p.confirmed_target_failures)
            .unwrap_or(0);
        let mut invalid_or_non_matching = existing
            .as_ref()
            .map(|p| p.invalid_or_non_matching)
            .unwrap_or(0);
        let mut total = already;

        let build_req = |i: usize| -> RunRequest {
            let fork_seed = derive_seed(failing_run.seed, step, i);
            RunRequest {
                runtime: template_req.runtime,
                target: failing_run.target.clone(),
                mode: RunMode::Fork {
                    parent_run_id: failing_run.run_id.clone(),
                    parent_dir: failing_dir.to_path_buf(),
                    from_step: step,
                },
                strategy: StrategyKind::Pct,
                seed: fork_seed,
                depth: failing_run.depth,
                max_steps: failing_run.max_steps,
                timeout_virtual_ns: failing_run.timeout_virtual_ns,
                debug: false,
                inputs_hash: failing_run.inputs_hash.clone(),
                runtime_version: failing_run.runtime_version.clone(),
                unmanaged_block_ms: template_req.unmanaged_block_ms,
                target_kind: template_req.target_kind.clone(),
                preempt_on: template_req.preempt_on.clone(),
                detect_external_io: template_req.detect_external_io,
                fail_on_external_io: template_req.fail_on_external_io,
                fault_inject: template_req.fault_inject.clone(),
                granularity: template_req.granularity.clone(),
                virtual_cpus: template_req.virtual_cpus,
                timezone: template_req.timezone.clone(),
                locale: template_req.locale.clone(),
                perturbations: template_req.perturbations.clone(),
                pct_horizon: template_req.pct_horizon,
                conflict_sites: Vec::new(),
                first_concurrent_step: None,
                last_concurrent_step: None,
                pass_fast: false,
                no_cache: false,
                wall_timeout_ms: template_req.wall_timeout_ms,
                forced_step: None,
                forced_tid: None,
                record_branch_points: false,
                port_isolation: false,
                port_range_base: None,
                port_range_size: None,
                netns: false,
                snapshot: template_req.snapshot.clone(),
                no_warm_pool: template_req.no_warm_pool,
            }
        };

        let mut cursor = already;
        while cursor < target_samples {
            // Stop early as soon as any sample passes:
            // - SEARCH_SAMPLES (8) & CONFIRM_LO_SAMPLES (24) only need >= 1 passing run.
            // - CONFIRM_HI_SAMPLES (24) only succeeds when ALL 24 fail.
            if !passing_runs.is_empty() {
                break;
            }

            let wave_end = (cursor + effective_jobs).min(target_samples);
            let indices: Vec<usize> = (cursor..wave_end).collect();
            let run_idx = |i: usize| -> Result<(usize, RunRecord)> {
                let req = build_req(i);
                let probe_idx = warm_run_seq.fetch_add(1, Ordering::Relaxed);
                let rec = execute_run_with_optional_warm_pool(
                    store,
                    adapter,
                    &req,
                    probe_idx,
                    warm_pool.as_ref(),
                )?;
                Ok((i, rec))
            };

            let mut wave_results: Vec<(usize, RunRecord)> = if let Some(ref p) = pool {
                p.install(|| {
                    indices
                        .into_par_iter()
                        .map(run_idx)
                        .collect::<Result<Vec<_>>>()
                })?
            } else {
                indices
                    .into_iter()
                    .map(run_idx)
                    .collect::<Result<Vec<_>>>()?
            };

            // Sort by sample index `i` so passing_fork_run_id and divergence analysis
            // remain 100% deterministic regardless of wave concurrency.
            wave_results.sort_by_key(|(i, _)| *i);

            for (_i, rec) in wave_results {
                probe_cleanup.push(rec.run_id.clone());
                // Stop incorporating later wave samples once the first eligible passing sample
                // is found (or abort threshold is hit), while still tracking temp artifacts for cleanup.
                if !passing_runs.is_empty() || divergence_aborted.get() {
                    continue;
                }
                samples_executed += 1;
                total += 1;
                all_run_ids.push(rec.run_id.clone());

                let outcome = classify_outcome(&rec);
                if rec.status == RunStatus::Divergence || !outcome.is_valid_run() {
                    all_failed = false;
                    invalid_or_non_matching += 1;
                    invalid_probes += 1;
                    consecutive_divergences += 1;
                    if invalid_probes >= 3 || consecutive_divergences >= 3 {
                        divergence_aborted.set(true);
                    }
                } else if outcome == OutcomeClass::TargetPass {
                    consecutive_divergences = 0;
                    // A pass is not a failure either way, but only an evidence-eligible
                    // pass (complete, no blocker, target entered, replayable, managed) may
                    // become the passing fork / bound the deciding step.
                    all_failed = false;
                    if crate::evidence::is_evidence_eligible(
                        &rec,
                        crate::evidence::EvidenceRole::PassingTwin,
                    ) {
                        passing_runs.push(rec.clone());
                        passing_candidates.push(rec);
                    }
                } else {
                    consecutive_divergences = 0;
                    if probe_matches_target_failure(failing_run, &rec) {
                        confirmed_target_failures += 1;
                    } else {
                        all_failed = false;
                        invalid_or_non_matching += 1;
                    }
                }
            }

            if divergence_aborted.get() {
                break;
            }

            cursor = wave_end;
        }

        let summary = ProbeSummary {
            all_failed: all_failed
                && !divergence_aborted.get()
                && confirmed_target_failures > 0
                && passing_runs.is_empty()
                && invalid_or_non_matching == 0,
            passing_runs,
            total_samples: total,
            confirmed_target_failures,
            invalid_or_non_matching,
            all_run_ids,
        };
        probe_cache.insert(step, summary.clone());
        Ok(summary)
    };

    let mut deciding_step: Option<u64> = None;
    let mut deciding_range: Option<(u64, u64)> = None;
    let mut passing_fork: Option<(u64, RunRecord)> = None;

    if n_steps > 0 {
        let p0 = run_probe(0, SEARCH_SAMPLES)?;
        if !divergence_aborted.get() {
            if p0.all_failed {
                let p0_confirm = run_probe(0, CONFIRM_LO_SAMPLES)?;
                if !divergence_aborted.get() && p0_confirm.all_failed {
                    deciding_step = Some(0);
                } else if !divergence_aborted.get() {
                    if let Some(pass) = p0_confirm.passing_runs.first() {
                        passing_fork = Some((0, pass.clone()));
                    }
                }
            } else if let Some(pass) = p0.passing_runs.first() {
                passing_fork = Some((0, pass.clone()));
            }
        }

        if !divergence_aborted.get() && deciding_step.is_none() && passing_fork.is_some() {
            let pn = run_probe(n_steps, SEARCH_SAMPLES)?;
            if !divergence_aborted.get() && pn.all_failed {
                let mut lo: u64 = 0;
                let mut hi: u64 = n_steps;
                while hi - lo > 1 && !divergence_aborted.get() {
                    let mid = lo + (hi - lo) / 2;
                    let pm = run_probe(mid, SEARCH_SAMPLES)?;
                    if divergence_aborted.get() {
                        break;
                    }
                    if pm.all_failed {
                        hi = mid;
                    } else {
                        lo = mid;
                    }
                }

                if !divergence_aborted.get() {
                    let lo_confirm = run_probe(lo, CONFIRM_LO_SAMPLES)?;
                    let hi_confirm = if !divergence_aborted.get() {
                        run_probe(hi, CONFIRM_HI_SAMPLES)?
                    } else {
                        ProbeSummary {
                            all_failed: false,
                            passing_runs: Vec::new(),
                            total_samples: 0,
                            confirmed_target_failures: 0,
                            invalid_or_non_matching: 0,
                            all_run_ids: Vec::new(),
                        }
                    };

                    if !divergence_aborted.get()
                        && !lo_confirm.passing_runs.is_empty()
                        && hi_confirm.all_failed
                    {
                        deciding_step = Some(hi);
                        passing_fork = Some((lo, lo_confirm.passing_runs[0].clone()));
                    } else if !divergence_aborted.get() {
                        // Range fallback when noisy/non-monotonic
                        let start = lo.saturating_sub(4);
                        let end = (hi + 4).min(n_steps);
                        let mut last_pass_step = if !lo_confirm.passing_runs.is_empty() {
                            Some((lo, lo_confirm.passing_runs[0].clone()))
                        } else {
                            None
                        };
                        let mut first_fail_step = if hi_confirm.all_failed { Some(hi) } else { None };

                        for s in start..=end {
                            let ps = run_probe(s, CONFIRM_HI_SAMPLES)?;
                            if divergence_aborted.get() {
                                break;
                            }
                            if !ps.passing_runs.is_empty() {
                                last_pass_step = Some((s, ps.passing_runs[0].clone()));
                            } else if ps.all_failed && first_fail_step.is_none() {
                                first_fail_step = Some(s);
                            }
                        }

                        if !divergence_aborted.get() {
                            if let Some((lp, pass_rec)) = last_pass_step {
                                passing_fork = Some((lp, pass_rec));
                                let rf = first_fail_step.unwrap_or(end).max(lp + 1);
                                deciding_range = Some((lp + 1, rf));
                            } else {
                                deciding_range = Some((start.max(1), end));
                            }
                        }
                    }
                }
            } else if !divergence_aborted.get() {
                if let Some(pass) = pn.passing_runs.first() {
                    passing_fork = Some((n_steps, pass.clone()));
                }
            }
        }
    }

    let deciding_event = deciding_step
        .and_then(|ds| failing_events.iter().find(|e| e.step == ds).cloned())
        .or_else(|| {
            deciding_step.and_then(|ds| {
                failing_events
                    .iter()
                    .rfind(|e| e.step <= ds)
                    .cloned()
            })
        });

    drop(warm_pool);

    // Retain the verified passing fork run (if any), and clean up other ephemeral probe runs.
    let keep_fork_id = passing_fork.as_ref().map(|(_, r)| r.run_id.clone());
    probe_cleanup.set_keep_run_id(keep_fork_id.clone());
    probe_cleanup.cleanup_now();

    // Collect all candidate passing runs for first-divergence analysis.
    let mut all_passing: Vec<RunRecord> = store.find_passing_runs_for(
        &failing_run.target,
        &failing_run.inputs_hash,
        &failing_run.granularity,
    )?;
    for r in extra_passing_runs {
        if r.status.is_pass()
            && r.granularity == failing_run.granularity
            && !all_passing.iter().any(|x| x.run_id == r.run_id)
        {
            all_passing.push(r.clone());
        }
    }
    if let Some((_, ref r)) = passing_fork {
        if !all_passing.iter().any(|x| x.run_id == r.run_id) {
            all_passing.push(r.clone());
        }
    }
    for r in passing_candidates {
        if keep_fork_id.as_deref() == Some(r.run_id.as_str())
            && !all_passing.iter().any(|x| x.run_id == r.run_id)
        {
            all_passing.push(r);
        }
    }

    let mut best_div: Option<(usize, FirstDivergenceReport)> = None;
    for pass_rec in all_passing {
        let Ok((_, pass_dir)) = store.resolve_run(&pass_rec.run_id) else {
            continue;
        };
        let Ok((pass_events, _)) = store.read_run_events(&pass_dir) else {
            continue;
        };
        let (shared_prefix, div_opt) = find_schedule_divergence(&pass_events, failing_events);
        if let Some(div) = div_opt {
            let replace = match &best_div {
                None => true,
                Some((best_len, _)) => shared_prefix > *best_len,
            };
            if replace {
                best_div = Some((
                    shared_prefix,
                    FirstDivergenceReport {
                        passing_run_id: pass_rec.run_id.clone(),
                        step: div.step,
                        expected: div.expected,
                        actual: div.actual,
                    },
                ));
            }
        }
    }

    let confidence_warning = compute_confidence_warning(
        failing_run,
        true,
        failing_events,
        deciding_step,
        deciding_range,
        divergence_aborted.get(),
        samples_executed,
    );

    Ok(AnalysisResult {
        failing_run_id: failing_run.run_id.clone(),
        deciding_step,
        deciding_range,
        deciding_event,
        passing_fork_run_id: passing_fork.as_ref().map(|(_, r)| r.run_id.clone()),
        passing_fork_step: passing_fork.as_ref().map(|(s, _)| *s),
        first_divergence: best_div.map(|(_, d)| d),
        samples_executed,
        confidence_warning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::PerturbationConfig;
    use crate::events::serialize_events;
    use crate::runner::{execute_single_run, WorkerCommand};
    use crate::schedule::{DecisionKind, Schedule, ScheduleStep};
    use crate::schema::{
        EventKind, FailureInfo, RunStatus, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
        DEFAULT_VIRTUAL_CPUS,
    };
    use tempfile::tempdir;

    /// Deterministic mock worker:
    /// - Fresh run (`mode == "run"`): seed 42 fails at step 6; seed 0 passes.
    /// - Fork (`mode == "fork"`):
    ///   - If `fork_from_step < 5`: passes if `seed % 2 == 0` (so `fails(k)` is false for k < 5!).
    ///   - If `fork_from_step >= 5`: always fails (deterministic once step 5 decision is taken!).
    /// Therefore `decidingStep` must be `5`!
    struct MockRaceAdapter;

    impl WorkerAdapter for MockRaceAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            config_path: &Path,
        ) -> Result<WorkerCommand> {
            // We invoke `/bin/sh -c` or `/usr/bin/env python3`? Even faster: we shouldn't depend on python3 in unit test,
            // Wait: on macOS `/bin/sh` is always present and fast, or we can run a tiny `sh` script!
            let script = r#"
cfg="$REWIND_CONFIG"
# Parse seed, mode, forkFromStep, runDir using sed/grep (POSIX shell)
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")
if [ -z "$fork_step" ]; then fork_step=0; fi

will_fail=0
if [ "$mode" = "run" ]; then
  if [ "$seed" -eq 42 ]; then will_fail=1; fi
elif [ "$mode" = "fork" ]; then
  if [ "$fork_step" -ge 5 ]; then
    will_fail=1
  else
    # deterministic pass when seed is even, fail when odd (avoid POSIX $((seed % 2)) signed i64 overflow)
    case "$seed" in
      *[13579]) will_fail=1 ;;
    esac
  fi
fi

# Emit 6 canonical events
cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"seed=$seed"}
{"step":1,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"app.py:10","res":"","detail":""}
{"step":2,"t":0,"tid":"T1","kind":"STEP","op":"line","loc":"app.py:20","res":"","detail":""}
{"step":3,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"app.py:11","res":"count","detail":""}
{"step":4,"t":0,"tid":"T1","kind":"MEM_READ","op":"read","loc":"app.py:21","res":"count","detail":""}
EOF

if [ "$will_fail" -eq 1 ]; then
  cat >> "$run_dir/events.jsonl" <<EOF
{"step":5,"t":0,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"app.py:22","res":"count","detail":"race"}
{"step":6,"t":0,"tid":"T0","kind":"RUN_END","op":"end","loc":"app.py:15","res":"","detail":"assertion failed"}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":6,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"count mismatch","step":6,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
else
  cat >> "$run_dir/events.jsonl" <<EOF
{"step":5,"t":0,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"app.py:12","res":"count","detail":"safe"}
{"step":6,"t":0,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"app.py:22","res":"count","detail":"safe"}
{"step":7,"t":0,"tid":"T0","kind":"RUN_END","op":"end","loc":"app.py:15","res":"","detail":"ok"}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":0,"failure":null}
EOF
  exit 0
fi
"#;
            let _ = config_path;
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script.to_string()],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn deciding_step_finder_and_first_divergence() {
        let _env_lock = crate::runner::KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = MockRaceAdapter;

        let base_req = RunRequest {
            runtime: RuntimeKind::Python,
            target: "app.py::test_race".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:testinputs".to_string(),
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
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        let mut pass_req = base_req.clone();
        pass_req.seed = 0;
        let pass_rec = execute_single_run(&store, &adapter, &pass_req).unwrap();
        assert_eq!(pass_rec.status, RunStatus::Pass);

        let mut fail_req = base_req.clone();
        fail_req.seed = 42;
        let fail_rec = execute_single_run(&store, &adapter, &fail_req).unwrap();
        assert_eq!(fail_rec.status, RunStatus::Fail);

        let (_, fail_dir) = store.resolve_run(&fail_rec.run_id).unwrap();
        let analysis = analyze_failure(
            &store,
            &adapter,
            &base_req,
            &fail_rec,
            &fail_dir,
            &[pass_rec.clone()],
            None,
        )
        .unwrap();

        assert_eq!(analysis.deciding_step, Some(5));
        assert_eq!(analysis.passing_fork_step, Some(4));
        assert!(analysis.passing_fork_run_id.is_some());
        let ev = analysis.deciding_event.expect("deciding_event");
        assert_eq!(ev.step, 5);
        assert_eq!(ev.tid, "T1");
        assert_eq!(ev.loc, "app.py:22");

        let div = analysis.first_divergence.expect("first_divergence");
        assert_eq!(div.step, 5);
        assert!(div.expected.contains("T0"));
        assert!(div.actual.contains("T1"));
    }

    /// `MockRaceAdapter`, except every passing run reports `validCompletion=false`.
    struct InvalidPassRaceAdapter;

    impl WorkerAdapter for InvalidPassRaceAdapter {
        fn build_command(
            &self,
            req: &RunRequest,
            run_dir: &Path,
            config_path: &Path,
        ) -> Result<WorkerCommand> {
            let mut cmd = MockRaceAdapter.build_command(req, run_dir, config_path)?;
            let patched = cmd.args[1].replace(
                r#""failure":null}"#,
                r#""failure":null,"validCompletion":false}"#,
            );
            assert_ne!(patched, cmd.args[1]);
            cmd.args[1] = patched;
            Ok(cmd)
        }
    }

    /// F-PROOF-08: a `pass` fork with `validCompletion=false` is not evidence and must never be
    /// taken as the passing side of the deciding-step search (before: decidingStep 5 with that
    /// fork as `passing_fork_run_id`).
    #[test]
    fn deciding_step_search_rejects_pass_fork_with_invalid_completion() {
        let _env_lock = crate::runner::KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = InvalidPassRaceAdapter;
        let mut base_req = make_blocker_template_req("app.py::test_race");
        base_req.runtime = RuntimeKind::Python;
        base_req.seed = 42;
        let fail_rec = execute_single_run(&store, &adapter, &base_req).unwrap();
        assert_eq!(fail_rec.status, RunStatus::Fail);
        let (_, fail_dir) = store.resolve_run(&fail_rec.run_id).unwrap();

        let analysis =
            analyze_failure(&store, &adapter, &base_req, &fail_rec, &fail_dir, &[], None).unwrap();
        assert_eq!(analysis.passing_fork_run_id, None);
        assert_eq!(analysis.passing_fork_step, None);
        assert_eq!(analysis.deciding_step, None);
    }

    #[test]
    fn parallel_waves_produce_deterministic_analysis_results() {
        let _env_lock = crate::runner::KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let adapter = MockRaceAdapter;
        let base_req = RunRequest {
            runtime: RuntimeKind::Python,
            target: "app.py::test_race".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:testinputs".to_string(),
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
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        let run_with_jobs = |jobs: Option<usize>| -> AnalysisResult {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let mut pass_req = base_req.clone();
            pass_req.seed = 0;
            let pass_rec = execute_single_run(&store, &adapter, &pass_req).unwrap();

            let mut fail_req = base_req.clone();
            fail_req.seed = 42;
            let fail_rec = execute_single_run(&store, &adapter, &fail_req).unwrap();
            let (_, fail_dir) = store.resolve_run(&fail_rec.run_id).unwrap();

            analyze_failure(
                &store,
                &adapter,
                &base_req,
                &fail_rec,
                &fail_dir,
                &[pass_rec],
                jobs,
            )
            .unwrap()
        };

        let seq = run_with_jobs(Some(1));
        let par4 = run_with_jobs(Some(4));
        let par_default = run_with_jobs(None);

        for par in [&par4, &par_default] {
            assert_eq!(par.deciding_step, seq.deciding_step);
            assert_eq!(par.deciding_range, seq.deciding_range);
            assert_eq!(par.passing_fork_step, seq.passing_fork_step);
            assert_eq!(par.passing_fork_run_id, seq.passing_fork_run_id);
            assert_eq!(
                par.deciding_event.as_ref().map(|e| (&e.step, &e.tid, &e.loc)),
                seq.deciding_event.as_ref().map(|e| (&e.step, &e.tid, &e.loc))
            );
            assert_eq!(
                par.first_divergence.as_ref().map(|d| (&d.passing_run_id, d.step)),
                seq.first_divergence.as_ref().map(|d| (&d.passing_run_id, d.step))
            );
        }
    }

    #[test]
    fn first_divergence_helper_identifies_exact_step() {
        let pass = vec![
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::RunStart,
                op: "start".into(),
                loc: "".into(),
                res: "".into(),
                detail: "".into(),
            },
            CanonicalEvent {
                step: 1,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::Step,
                op: "line".into(),
                loc: "a.py:1".into(),
                res: "".into(),
                detail: "".into(),
            },
            CanonicalEvent {
                step: 2,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::MemWrite,
                op: "write".into(),
                loc: "a.py:2".into(),
                res: "x".into(),
                detail: "".into(),
            },
        ];
        let mut fail = pass.clone();
        fail[2].tid = "T1".into();
        fail[2].loc = "a.py:9".into();

        let (shared, div) = find_schedule_divergence(&pass, &fail);
        assert_eq!(shared, 1);
        let div = div.unwrap();
        assert_eq!(div.step, 2);
        assert!(div.expected.contains("T0"));
        assert!(div.actual.contains("T1"));
    }

    #[test]
    fn dummy_types_compile_and_serialize() {
        let _ = serialize_events(&[]).unwrap();
        let _ = Schedule::new(
            1,
            vec![ScheduleStep {
                thread_id: 0,
                kind: DecisionKind::Run,
                clock_advance_ns: None,
            }],
        );
        let _ = FailureInfo {
            kind: "assertion".into(),
            message: "bad".into(),
            step: Some(1),
            thread: Some("T0".into()),
            location: None,
            deadlock: None,
            divergence: None,
        };
    }

    #[test]
    fn analyze_failure_handles_missing_events_jsonl_cleanly() {
        let _env_lock = crate::runner::KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = MockRaceAdapter;
        let run_id = "missing-events-run".to_string();
        let run_dir = store.root().join(&run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        let fail_rec = RunRecord {
            format_version: 1,
            run_id: run_id.clone(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "com.example.Missing#test".to_string(),
            command: vec![],
            inputs_hash: "sha256:00".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Error,
            exit_code: 1,
            steps: 0,
            virtual_time_ns: 0,
            event_count: 0,
            event_hash: crate::events::compute_event_hash(b""),
            failure: Some(FailureInfo {
                kind: "nonzero_exit".into(),
                message: "ClassNotFoundException".into(),
                step: None,
                thread: None,
                location: None,
                deadlock: None,
                divergence: None,
            }),
            started_at_utc: "2026-01-01T00:00:00Z".to_string(),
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
        store.write_run_record(&run_dir, &fail_rec).unwrap();

        let template_req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: fail_rec.target.clone(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: fail_rec.inputs_hash.clone(),
            runtime_version: fail_rec.runtime_version.clone(),
            unmanaged_block_ms: 2000,
            target_kind: "junit".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        let analysis = analyze_failure(
            &store,
            &adapter,
            &template_req,
            &fail_rec,
            &run_dir,
            &[],
            Some(1),
        )
        .unwrap();
        assert_eq!(analysis.failing_run_id, run_id);
        assert_eq!(analysis.deciding_step, None);
        assert_eq!(analysis.samples_executed, 0);
    }

    #[test]
    fn first_divergence_ignores_passing_baselines_with_mismatched_granularity() {
        let _env_lock = crate::runner::KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let adapter = MockRaceAdapter;

        // Passing baseline with "sync" granularity sharing steps 0..=1 (longer prefix than
        // MockRaceAdapter's fork which diverges at step 1) so without granularity filtering
        // best_div would pick "pass-sync-1".
        let pass_sync_id = "pass-sync-1".to_string();
        let pass_sync_dir = store.root().join(&pass_sync_id);
        std::fs::create_dir_all(&pass_sync_dir).unwrap();
        let pass_sync_events = vec![
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::RunStart,
                op: "start".into(),
                loc: String::new(),
                res: String::new(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 1,
                t: 0,
                tid: "T1".into(),
                kind: EventKind::Step,
                op: "line".into(),
                loc: "App.java:20".into(),
                res: String::new(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 2,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::SyncAcquire,
                op: "lock".into(),
                loc: "App.java:30".into(),
                res: "L1".into(),
                detail: String::new(),
            },
        ];
        std::fs::write(
            pass_sync_dir.join("events.jsonl"),
            serialize_events(&pass_sync_events).unwrap(),
        )
        .unwrap();
        let pass_sync_rec = RunRecord {
            format_version: 1,
            run_id: pass_sync_id,
            runtime: RuntimeKind::Jvm,
            runtime_version: "17".to_string(),
            target: "com.example.Gran#test".to_string(),
            command: vec![],
            inputs_hash: "sha256:gran".to_string(),
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Pass,
            exit_code: 0,
            steps: 2,
            virtual_time_ns: 0,
            event_count: 2,
            event_hash: crate::events::compute_event_hash(b"sync"),
            failure: None,
            started_at_utc: "2026-01-01T00:00:00Z".to_string(),
            duration_ms: 1,
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "sync".to_string(),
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
        store.write_run_record(&pass_sync_dir, &pass_sync_rec).unwrap();

        // Failing run with "full" granularity (empty schedule so deciding_step == 0 and no fork probes)
        let fail_id = "fail-full-1".to_string();
        let fail_dir = store.root().join(&fail_id);
        std::fs::create_dir_all(&fail_dir).unwrap();
        let fail_events = vec![
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::RunStart,
                op: "start".into(),
                loc: String::new(),
                res: String::new(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 1,
                t: 0,
                tid: "T1".into(),
                kind: EventKind::Step,
                op: "line".into(),
                loc: "App.java:20".into(),
                res: String::new(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 2,
                t: 0,
                tid: "T1".into(),
                kind: EventKind::SyncAcquire,
                op: "lock".into(),
                loc: "App.java:40".into(),
                res: "L1".into(),
                detail: String::new(),
            },
        ];
        std::fs::write(
            fail_dir.join("events.jsonl"),
            serialize_events(&fail_events).unwrap(),
        )
        .unwrap();
        Schedule::new(1, vec![])
            .write_to_file(&fail_dir.join("schedule.bin"))
            .unwrap();

        let fail_rec = RunRecord {
            run_id: fail_id,
            status: RunStatus::Fail,
            exit_code: 1,
            granularity: "full".to_string(),
            ..pass_sync_rec.clone()
        };
        store.write_run_record(&fail_dir, &fail_rec).unwrap();

        let template_req = RunRequest {
            runtime: RuntimeKind::Jvm,
            target: fail_rec.target.clone(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 1,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: fail_rec.inputs_hash.clone(),
            runtime_version: fail_rec.runtime_version.clone(),
            unmanaged_block_ms: 2000,
            target_kind: "junit".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        // Even when passed via store AND extra_passing_runs, "sync" baseline must be ignored for "full" fail
        let analysis = analyze_failure(
            &store,
            &adapter,
            &template_req,
            &fail_rec,
            &fail_dir,
            &[pass_sync_rec],
            Some(1),
        )
        .unwrap();
        assert_ne!(
            analysis.first_divergence.as_ref().map(|d| d.passing_run_id.as_str()),
            Some("pass-sync-1"),
            "mismatched granularity baseline must not be selected for first_divergence: {:?}",
            analysis.first_divergence
        );
        assert_eq!(analysis.first_divergence.as_ref().map(|d| d.step), Some(1));
    }

    #[test]
    fn confidence_helpers_compute_expected_bounds_and_seed_counts() {
        assert_eq!(zero_failure_confidence_upper_bound(0, 0.95), None);
        assert_eq!(zero_failure_confidence_upper_bound(24, 0.0), None);
        assert_eq!(zero_failure_confidence_upper_bound(24, 1.0), None);
        assert_eq!(zero_failure_confidence_upper_bound(24, f64::NAN), None);

        let ub24 = zero_failure_confidence_upper_bound(24, 0.95).unwrap();
        assert!((ub24 - 0.117347).abs() < 1e-4, "ub24={ub24}");
        let ub200 = zero_failure_confidence_upper_bound(200, 0.95).unwrap();
        assert!((ub200 - 0.014867).abs() < 1e-4, "ub200={ub200}");

        assert_eq!(recommended_verify_seeds(0, 100, 0.95), 200);
        assert_eq!(recommended_verify_seeds(10, 0, 0.95), 200);
        assert_eq!(recommended_verify_seeds(50, 100, 0.95), 200);
        assert_eq!(recommended_verify_seeds(100, 100, 0.95), 200);
        // p_hat = 1/100 = 0.01 -> ceil(ln(0.05)/ln(0.99)) = 299
        assert_eq!(recommended_verify_seeds(1, 100, 0.95), 299);
    }

    #[test]
    fn adaptive_24_samples_detects_rare_passing_schedule_and_populates_confidence_warning() {
        let _env_lock = crate::runner::KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Rare passing schedule (~12.5% = 3 in 24 seeds, specifically only indices 18, 21, 23)
        // for fork_from_step < 5, and always fails for fork_from_step >= 5.
        let mut passing_seeds = std::collections::BTreeSet::new();
        for step in 0..5u64 {
            for idx in [18usize, 21, 23] {
                passing_seeds.insert(derive_seed(42, step, idx));
            }
        }
        let passing_seeds_json = serde_json::to_string(&passing_seeds).unwrap();

        struct RarePassAdapter {
            passing_seeds_json: String,
        }
        impl WorkerAdapter for RarePassAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = format!(
                    r#"
import json, os, sys
PASSING_SEEDS = set({passing_seeds_json})
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
seed = int(cfg["seed"])
fork_step = cfg.get("forkFromStep")
events = [
    {{"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""}},
    {{"step": 1, "t": 100, "tid": "T0", "kind": "THREAD_CREATE", "op": "start", "loc": "app.py:1", "res": "T1", "detail": ""}},
    {{"step": 2, "t": 200, "tid": "T0", "kind": "STEP", "op": "line", "loc": "app.py:2", "res": "", "detail": ""}},
    {{"step": 3, "t": 300, "tid": "T1", "kind": "STEP", "op": "line", "loc": "app.py:3", "res": "", "detail": ""}},
    {{"step": 4, "t": 400, "tid": "T0", "kind": "STEP", "op": "line", "loc": "app.py:4", "res": "", "detail": ""}},
    {{"step": 5, "t": 500, "tid": "T1", "kind": "STEP", "op": "line", "loc": "app.py:5", "res": "", "detail": ""}},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
passed = (mode == "fork" and fork_step is not None and fork_step < 5 and seed in PASSING_SEEDS)
res = {{
    "status": "pass" if passed else "fail",
    "exitCode": 0 if passed else 1,
    "steps": 5,
    "virtualTimeNs": 500,
    "failure": None if passed else {{"kind": "assertion", "message": "boom", "step": 5, "thread": "T1", "location": None, "deadlock": None, "divergence": None}}
}}
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#,
                    passing_seeds_json = self.passing_seeds_json
                );
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script,
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let adapter = RarePassAdapter { passing_seeds_json };

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let base_req = RunRequest {
            runtime: RuntimeKind::Python,
            target: "app.py::test_rare".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 42,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:rare".to_string(),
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
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        let fail_rec = execute_single_run(&store, &adapter, &base_req).unwrap();
        let (_, fail_dir) = store.resolve_run(&fail_rec.run_id).unwrap();
        let res = analyze_failure(&store, &adapter, &base_req, &fail_rec, &fail_dir, &[], Some(2)).unwrap();
        // The initial eight samples miss every passing seed. Confirmation
        // contradicts the midpoint and the bounded range scan recovers step 4.
        assert_eq!(res.deciding_step, None);
        assert_eq!(res.deciding_range, Some((5, 5)));
        assert_eq!(res.passing_fork_step, Some(4));
        assert!(res.confidence_warning.unwrap().contains("decidingRange"));

        // Now verify confidence_warning when deciding_step == Some(0) despite multi-thread events:
        struct AlwaysFailAdapter;
        impl WorkerAdapter for AlwaysFailAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
    {"step": 1, "t": 100, "tid": "T0", "kind": "THREAD_CREATE", "op": "start", "loc": "app.py:1", "res": "T1", "detail": ""},
    {"step": 2, "t": 200, "tid": "T1", "kind": "STEP", "op": "line", "loc": "app.py:2", "res": "", "detail": ""},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
res = {"status": "fail", "exitCode": 1, "steps": 2, "virtualTimeNs": 200, "failure": {"kind": "assertion", "message": "det", "step": 2, "thread": "T1", "location": None, "deadlock": None, "divergence": None}}
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let det_fail_rec = execute_single_run(&store, &AlwaysFailAdapter, &base_req).unwrap();
        let (_, det_dir) = store.resolve_run(&det_fail_rec.run_id).unwrap();
        let det_res = analyze_failure(&store, &AlwaysFailAdapter, &base_req, &det_fail_rec, &det_dir, &[], Some(2)).unwrap();
        assert_eq!(det_res.deciding_step, Some(0));
        let warn = det_res.confidence_warning.expect("expected confidence_warning");
        assert!(warn.contains("24/24"), "unexpected warning: {warn}");

        // And unmanaged_threads_observed > 0 produces a warning too:
        let mut unmanaged_rec = fail_rec.clone();
        unmanaged_rec.unmanaged_threads_observed = Some(2);
        let unm_warn = compute_confidence_warning(&unmanaged_rec, true, &[], Some(5), None, false, 0);
        assert!(unm_warn.is_some());
    }

    #[test]
    fn analyze_failure_aborts_early_after_three_consecutive_divergences() {
        let _env_lock = crate::runner::KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));

        struct DivergingForkAdapter;
        impl WorkerAdapter for DivergingForkAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
import json, os, sys
with open(sys.argv[1]) as f:
    cfg = json.load(f)
run_dir = cfg["runDir"]
mode = cfg["mode"]
events = [
    {"step": 0, "t": 0, "tid": "T0", "kind": "RUN_START", "op": "start", "loc": "", "res": "", "detail": ""},
    {"step": 1, "t": 100, "tid": "T0", "kind": "STEP", "op": "work", "loc": "app.py:1", "res": "", "detail": ""},
    {"step": 2, "t": 200, "tid": "T1", "kind": "STEP", "op": "work", "loc": "app.py:2", "res": "", "detail": ""},
    {"step": 3, "t": 300, "tid": "T0", "kind": "STEP", "op": "work", "loc": "app.py:3", "res": "", "detail": ""},
]
with open(os.path.join(run_dir, "events.jsonl"), "w") as out:
    for ev in events:
        out.write(json.dumps(ev, separators=(",", ":")) + "\n")
if mode == "fork":
    res = {
        "status": "divergence",
        "exitCode": 1,
        "steps": 1,
        "virtualTimeNs": 100,
        "failure": {"kind": "divergence", "message": "replay diverged", "step": 1, "thread": "T0", "location": None, "deadlock": None, "divergence": None},
    }
else:
    res = {
        "status": "fail",
        "exitCode": 1,
        "steps": 3,
        "virtualTimeNs": 300,
        "failure": {"kind": "assertion", "message": "failed", "step": 3, "thread": "T0", "location": None, "deadlock": None, "divergence": None},
    }
with open(os.path.join(run_dir, ".worker_result.json"), "w") as out:
    json.dump(res, out)
"#;
                Ok(WorkerCommand {
                    program: "python3".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        config_path.to_string_lossy().into_owned(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let base_req = RunRequest {
            runtime: RuntimeKind::Python,
            target: "app.py::test_div".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 1,
            depth: 2,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:div".to_string(),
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
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        let fail_rec = execute_single_run(&store, &DivergingForkAdapter, &base_req).unwrap();
        let (_, fail_dir) = store.resolve_run(&fail_rec.run_id).unwrap();
        let res = analyze_failure(
            &store,
            &DivergingForkAdapter,
            &base_req,
            &fail_rec,
            &fail_dir,
            &[],
            Some(1),
        )
        .unwrap();

        assert_eq!(res.samples_executed, 3);
        assert_eq!(res.deciding_step, None);
        assert_eq!(res.deciding_range, None);
        let warn = res.confidence_warning.expect("expected divergence abort warning");
        assert!(
            warn.contains("divergences"),
            "unexpected warning: {warn}"
        );
    }

    #[test]
    fn analyze_failure_reuses_warm_worker_pool_and_cleans_transient_probes() {
        use std::collections::BTreeSet;
        use std::fs;

        struct KeepProbesGuard {
            prev: Option<std::ffi::OsString>,
        }
        impl Drop for KeepProbesGuard {
            fn drop(&mut self) {
                match &self.prev {
                    Some(v) => std::env::set_var("REWIND_KEEP_PROBES", v),
                    None => std::env::remove_var("REWIND_KEEP_PROBES"),
                }
            }
        }

        struct WarmRaceAdapter {
            pid_log: std::path::PathBuf,
        }

        impl WorkerAdapter for WarmRaceAdapter {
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
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")
fork_step=$(sed -n 's/.*"forkFromStep": *\([0-9]*\).*/\1/p' "$cfg")
if [ -z "$fork_step" ]; then fork_step=0; fi
echo "oneshot:$$" >> "{log}"
will_fail=0
if [ "$mode" = "run" ]; then
  if [ "$seed" -eq 42 ]; then will_fail=1; fi
elif [ "$mode" = "fork" ]; then
  if [ "$fork_step" -ge 5 ]; then
    will_fail=1
  else
    case "$seed" in
      *[13579]) will_fail=1 ;;
    esac
  fi
fi
cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"seed=$seed"}}
{{"step":1,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"app.py:10","res":"","detail":""}}
{{"step":2,"t":0,"tid":"T1","kind":"STEP","op":"line","loc":"app.py:20","res":"","detail":""}}
{{"step":3,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"app.py:11","res":"count","detail":""}}
{{"step":4,"t":0,"tid":"T1","kind":"MEM_READ","op":"read","loc":"app.py:21","res":"count","detail":""}}
EOF
if [ "$will_fail" -eq 1 ]; then
  cat >> "$run_dir/events.jsonl" <<EOF
{{"step":5,"t":0,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"app.py:22","res":"count","detail":"race"}}
{{"step":6,"t":0,"tid":"T0","kind":"RUN_END","op":"end","loc":"app.py:15","res":"","detail":"assertion failed"}}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":6,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"count mismatch","step":6,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
  exit 1
else
  cat >> "$run_dir/events.jsonl" <<EOF
{{"step":5,"t":0,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"app.py:12","res":"count","detail":"safe"}}
{{"step":6,"t":0,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"app.py:22","res":"count","detail":"safe"}}
{{"step":7,"t":0,"tid":"T0","kind":"RUN_END","op":"end","loc":"app.py:15","res":"","detail":"ok"}}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":0,"failure":null}}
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
      seed=$(printf '%s\n' "$line" | sed -n 's/.*"seed":\([0-9]*\).*/\1/p')
      fork_step=$(printf '%s\n' "$line" | sed -n 's/.*"forkFromStep":\([0-9]*\).*/\1/p')
      if [ -z "$fork_step" ]; then fork_step=0; fi
      echo "warm:$$" >> "{log}"
      will_fail=0
      if [ "$fork_step" -ge 5 ]; then
        will_fail=1
      else
        case "$seed" in
          *[13579]) will_fail=1 ;;
        esac
      fi
      cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"seed=$seed"}}
{{"step":1,"t":0,"tid":"T0","kind":"STEP","op":"line","loc":"app.py:10","res":"","detail":""}}
{{"step":2,"t":0,"tid":"T1","kind":"STEP","op":"line","loc":"app.py:20","res":"","detail":""}}
{{"step":3,"t":0,"tid":"T0","kind":"MEM_READ","op":"read","loc":"app.py:11","res":"count","detail":""}}
{{"step":4,"t":0,"tid":"T1","kind":"MEM_READ","op":"read","loc":"app.py:21","res":"count","detail":""}}
EOF
      if [ "$will_fail" -eq 1 ]; then
        cat >> "$run_dir/events.jsonl" <<EOF
{{"step":5,"t":0,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"app.py:22","res":"count","detail":"race"}}
{{"step":6,"t":0,"tid":"T0","kind":"RUN_END","op":"end","loc":"app.py:15","res":"","detail":"assertion failed"}}
EOF
        printf '{{"status":"fail","exitCode":1,"steps":6,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"count mismatch","step":6,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}\n'
      else
        cat >> "$run_dir/events.jsonl" <<EOF
{{"step":5,"t":0,"tid":"T0","kind":"MEM_WRITE","op":"write","loc":"app.py:12","res":"count","detail":"safe"}}
{{"step":6,"t":0,"tid":"T1","kind":"MEM_WRITE","op":"write","loc":"app.py:22","res":"count","detail":"safe"}}
{{"step":7,"t":0,"tid":"T0","kind":"RUN_END","op":"end","loc":"app.py:15","res":"","detail":"ok"}}
EOF
        printf '{{"status":"pass","exitCode":0,"steps":7,"virtualTimeNs":0,"failure":null}}\n'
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

        let _lock = crate::runner::KEEP_PROBES_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env_guard = KeepProbesGuard {
            prev: std::env::var_os("REWIND_KEEP_PROBES"),
        };
        std::env::remove_var("REWIND_KEEP_PROBES");

        let dir = tempdir().unwrap();
        let store1 = RunStore::new(dir.path().join("runs1"));
        let pid_log1 = dir.path().join("pids1.log");
        let adapter1 = WarmRaceAdapter {
            pid_log: pid_log1.clone(),
        };

        let base_req = RunRequest {
            runtime: RuntimeKind::Python,
            target: "app.py::test_race".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 42,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:warm".to_string(),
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
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        };

        let fail_rec = execute_single_run(&store1, &adapter1, &base_req).unwrap();
        let (_, fail_dir) = store1.resolve_run(&fail_rec.run_id).unwrap();
        let _ = fs::remove_file(&pid_log1);

        let res1 = analyze_failure(
            &store1,
            &adapter1,
            &base_req,
            &fail_rec,
            &fail_dir,
            &[],
            Some(1),
        )
        .unwrap();
        assert_eq!(res1.deciding_step, Some(5));
        let pass_id = res1
            .passing_fork_run_id
            .clone()
            .expect("expected passing_fork_run_id");

        let log1 = fs::read_to_string(&pid_log1).unwrap();
        let warm_pids: BTreeSet<&str> = log1
            .lines()
            .filter_map(|l| l.strip_prefix("warm:"))
            .collect();
        let warm_count = log1.lines().filter(|l| l.starts_with("warm:")).count();
        assert!(
            !warm_pids.is_empty() && warm_pids.len() <= 2,
            "expected warm server PID reuse across probes (got {} PIDs): {log1}",
            warm_pids.len()
        );
        assert!(
            warm_count > 10 && warm_count >= warm_pids.len() * 10,
            "expected warm server to handle probes: {log1}"
        );

        let remaining1 = store1.list_runs(None, None, 0).unwrap();
        assert_eq!(
            remaining1.len(),
            2,
            "expected only failing_run + passing_fork_run_id on disk, got {:?}",
            remaining1.iter().map(|r| &r.run_id).collect::<Vec<_>>()
        );
        assert!(remaining1.iter().any(|r| r.run_id == fail_rec.run_id));
        assert!(remaining1.iter().any(|r| r.run_id == pass_id));

        // Verify `no_warm_pool: true` disables the warm server and `REWIND_KEEP_PROBES=1` keeps probes.
        std::env::set_var("REWIND_KEEP_PROBES", "1");
        let store2 = RunStore::new(dir.path().join("runs2"));
        let pid_log2 = dir.path().join("pids2.log");
        let adapter2 = WarmRaceAdapter {
            pid_log: pid_log2.clone(),
        };
        let mut no_warm_req = base_req.clone();
        no_warm_req.no_warm_pool = true;

        let fail_rec2 = execute_single_run(&store2, &adapter2, &no_warm_req).unwrap();
        let (_, fail_dir2) = store2.resolve_run(&fail_rec2.run_id).unwrap();
        let _ = fs::remove_file(&pid_log2);

        let res2 = analyze_failure(
            &store2,
            &adapter2,
            &no_warm_req,
            &fail_rec2,
            &fail_dir2,
            &[],
            Some(1),
        )
        .unwrap();
        assert_eq!(res2.deciding_step, Some(5));
        let log2 = fs::read_to_string(&pid_log2).unwrap();
        assert!(
            !log2.lines().any(|l| l.starts_with("warm:")),
            "no_warm_pool should skip warm server: {log2}"
        );
        assert!(log2.lines().any(|l| l.starts_with("oneshot:")));

        let remaining2 = store2.list_runs(None, None, 0).unwrap();
        assert!(
            remaining2.len() > 2,
            "REWIND_KEEP_PROBES=1 should keep transient probes on disk, got {}",
            remaining2.len()
        );
    }

    fn make_blocker_test_record(run_id: &str, steps: u64) -> RunRecord {
        RunRecord {
            format_version: 1,
            run_id: run_id.to_string(),
            runtime: RuntimeKind::Jvm,
            runtime_version: "21".to_string(),
            target: "com.example.BlockerTest#testIt".to_string(),
            command: vec![],
            inputs_hash: "sha256:blocker".to_string(),
            strategy: StrategyKind::Pct,
            seed: 1,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            parent_run_id: None,
            fork_from_step: None,
            status: RunStatus::Fail,
            exit_code: 1,
            steps,
            virtual_time_ns: 0,
            event_count: 1,
            event_hash: crate::events::compute_event_hash(b"blocker"),
            failure: Some(FailureInfo {
                kind: "assertion".into(),
                message: "init failed".into(),
                step: Some(0),
                thread: Some("T0".into()),
                location: None,
                deadlock: None,
                divergence: None,
            }),
            started_at_utc: "2026-12-12T00:00:00Z".to_string(),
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
            target_reached: Some(true),
            target_name: None,
            target_entry: Some(true),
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

    fn make_blocker_template_req(target: &str) -> RunRequest {
        RunRequest {
            runtime: RuntimeKind::Jvm,
            target: target.to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 1,
            depth: 3,
            max_steps: 100,
            timeout_virtual_ns: 1_000_000_000,
            debug: false,
            inputs_hash: "sha256:blocker".to_string(),
            runtime_version: "21".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "junit".to_string(),
            preempt_on: "line".to_string(),
            detect_external_io: false,
            fail_on_external_io: false,
            fault_inject: Vec::new(),
            granularity: "full".to_string(),
            virtual_cpus: DEFAULT_VIRTUAL_CPUS,
            timezone: DEFAULT_TIMEZONE.to_string(),
            locale: DEFAULT_LOCALE.to_string(),
            perturbations: PerturbationConfig::default(),
            pct_horizon: None,
            conflict_sites: Vec::new(),
            first_concurrent_step: None,
            last_concurrent_step: None,
            pass_fast: false,
            no_cache: false,
            wall_timeout_ms: crate::schema::DEFAULT_WALL_TIMEOUT_MS,
            forced_step: None,
            forced_tid: None,
            record_branch_points: false,
            port_isolation: false,
            port_range_base: None,
            port_range_size: None,
            netns: false,
            snapshot: crate::snapshot::SnapshotRunConfig::default(),
            no_warm_pool: false,
        }
    }

    #[test]
    fn analyze_failure_omits_deciding_step_for_clinit_blocker() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let run_id = "blocker-clinit".to_string();
        let run_dir = store.root().join(&run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        let events = vec![
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::RunStart,
                op: "start".into(),
                loc: String::new(),
                res: String::new(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 1,
                t: 1,
                tid: "T0".into(),
                kind: EventKind::Step,
                op: "clinit".into(),
                loc: "BrokenInit.java:12".into(),
                res: String::new(),
                detail: String::new(),
            },
        ];
        std::fs::write(run_dir.join("events.jsonl"), serialize_events(&events).unwrap()).unwrap();

        let mut fail_rec = make_blocker_test_record(&run_id, 1);
        fail_rec.first_blocker = Some(crate::schema::BlockerInfo {
            phase: "clinit".to_string(),
            class_name: Some("com.example.BrokenInit".to_string()),
            exception_type: Some("java.lang.ExceptionInInitializerError".to_string()),
            message: "static init failed".to_string(),
            stack_top: None,
        });
        store.write_run_record(&run_dir, &fail_rec).unwrap();

        let template_req = make_blocker_template_req(&fail_rec.target);
        let analysis = analyze_failure(
            &store,
            &MockRaceAdapter,
            &template_req,
            &fail_rec,
            &run_dir,
            &[],
            Some(1),
        )
        .unwrap();

        assert_eq!(analysis.deciding_step, None);
        assert_eq!(analysis.deciding_range, None);
        assert_eq!(analysis.deciding_event, None);
        assert_eq!(analysis.samples_executed, 0);
        let warn = analysis.confidence_warning.expect("expected confidence_warning");
        assert!(warn.contains("clinit"), "missing clinit in: {warn}");
        assert!(warn.contains("BrokenInit"), "missing class_name in: {warn}");
        assert!(warn.contains("ExceptionInInitializerError"), "missing exception_type in: {warn}");
        assert!(warn.contains("static init failed"), "missing message in: {warn}");
    }

    #[test]
    fn analyze_failure_omits_deciding_step_when_valid_completion_false() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let run_id = "invalid-completion".to_string();
        let run_dir = store.root().join(&run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        let events = vec![
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::RunStart,
                op: "start".into(),
                loc: String::new(),
                res: String::new(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 1,
                t: 1,
                tid: "T0".into(),
                kind: EventKind::Step,
                op: "line".into(),
                loc: "App.java:10".into(),
                res: String::new(),
                detail: String::new(),
            },
        ];
        std::fs::write(run_dir.join("events.jsonl"), serialize_events(&events).unwrap()).unwrap();

        let mut fail_rec = make_blocker_test_record(&run_id, 1);
        fail_rec.valid_completion = Some(false);
        store.write_run_record(&run_dir, &fail_rec).unwrap();

        let template_req = make_blocker_template_req(&fail_rec.target);
        let analysis = analyze_failure(
            &store,
            &MockRaceAdapter,
            &template_req,
            &fail_rec,
            &run_dir,
            &[],
            Some(1),
        )
        .unwrap();

        assert_eq!(analysis.deciding_step, None);
        assert_eq!(analysis.samples_executed, 0);
        assert!(analysis.confidence_warning.is_some());
    }

    /// Shape the JVM agent writes for a scheduler abort inside the target: status deadlock /
    /// timeout, `validCompletion=false`, and a `firstBlocker` echoing the abort (phase `target`).
    fn make_schedule_verdict_record(status: RunStatus, kind: &str, message: &str) -> RunRecord {
        let mut rec = make_blocker_test_record("schedule-verdict", 17);
        rec.status = status;
        rec.failure = Some(FailureInfo {
            kind: kind.into(),
            message: message.into(),
            step: Some(17),
            thread: Some("T1".into()),
            location: None,
            deadlock: None,
            divergence: None,
        });
        rec.valid_completion = Some(false);
        rec.first_blocker = Some(crate::schema::BlockerInfo {
            phase: "target".to_string(),
            class_name: Some(rec.target.clone()),
            exception_type: Some("dev.rewind.rt.RewindAbortError".to_string()),
            message: message.to_string(),
            stack_top: None,
        });
        rec
    }

    #[test]
    fn analyze_failure_bisects_schedule_verdict_deadlock_and_timeout_despite_abort_echo() {
        let deadlock = make_schedule_verdict_record(
            RunStatus::Deadlock,
            "deadlock",
            "deadlock detected: T1 (holds [lock:1], waits for lock:2) -> T2 (holds [lock:2], waits for lock:1)",
        );
        assert!(!is_blocker_or_non_target_run(&deadlock, &[]));

        // A `--max-steps` budget stop is censored data, never bisected (F-CORE-01).
        for kind in ["timeout", "step_budget_exhausted"] {
            let max_steps =
                make_schedule_verdict_record(RunStatus::Timeout, kind, "max_steps exceeded (100)");
            assert!(is_blocker_or_non_target_run(&max_steps, &[]), "{kind}");
        }

        // Echo written via recordFirstBlockerFromAbortLocked: exceptionType is the abort kind.
        let mut vtimeout = make_schedule_verdict_record(
            RunStatus::Timeout,
            "timeout",
            "virtual timeout exceeded (1000000000ns)",
        );
        vtimeout.first_blocker.as_mut().unwrap().exception_type = Some("timeout".to_string());
        assert!(!is_blocker_or_non_target_run(&vtimeout, &[]));
    }

    #[test]
    fn analyze_failure_keeps_blocker_for_schedule_verdict_with_genuine_blocker_or_wall_timeout() {
        let msg = "deadlock detected: T1 -> T2";
        let mut setup = make_schedule_verdict_record(RunStatus::Deadlock, "deadlock", msg);
        setup.first_blocker.as_mut().unwrap().phase = "before_each".to_string();
        assert!(is_blocker_or_non_target_run(&setup, &[]));

        let mut other_exc = make_schedule_verdict_record(RunStatus::Deadlock, "deadlock", msg);
        {
            let b = other_exc.first_blocker.as_mut().unwrap();
            b.exception_type = Some("java.lang.IllegalStateException".to_string());
            b.message = "pool closed".to_string();
        }
        assert!(is_blocker_or_non_target_run(&other_exc, &[]));

        let wall = make_schedule_verdict_record(RunStatus::Timeout, "wall_timeout", "exceeded 60000ms");
        assert!(is_blocker_or_non_target_run(&wall, &[]));

        let mut non_replayable = make_schedule_verdict_record(RunStatus::Deadlock, "deadlock", msg);
        non_replayable.replayable = Some(false);
        assert!(is_blocker_or_non_target_run(&non_replayable, &[]));

        let mut zero_steps = make_schedule_verdict_record(RunStatus::Deadlock, "deadlock", msg);
        zero_steps.steps = 0;
        assert!(is_blocker_or_non_target_run(&zero_steps, &[]));
    }

    #[test]
    fn analyze_failure_omits_deciding_step_for_zero_steps_only_start_events() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let run_id = "zero-steps-start-only".to_string();
        let run_dir = store.root().join(&run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        let events = vec![
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::RunStart,
                op: "start".into(),
                loc: String::new(),
                res: String::new(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::Step,
                op: "TARGET_START".into(),
                loc: String::new(),
                res: String::new(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 0,
                t: 0,
                tid: "T0".into(),
                kind: EventKind::RunEnd,
                op: "end".into(),
                loc: String::new(),
                res: String::new(),
                detail: String::new(),
            },
        ];
        std::fs::write(run_dir.join("events.jsonl"), serialize_events(&events).unwrap()).unwrap();

        let fail_rec = make_blocker_test_record(&run_id, 0);
        store.write_run_record(&run_dir, &fail_rec).unwrap();

        let template_req = make_blocker_template_req(&fail_rec.target);
        let analysis = analyze_failure(
            &store,
            &MockRaceAdapter,
            &template_req,
            &fail_rec,
            &run_dir,
            &[],
            Some(1),
        )
        .unwrap();

        assert_eq!(analysis.deciding_step, None);
        assert_eq!(analysis.samples_executed, 0);
        assert!(analysis.confidence_warning.is_some());
    }

    #[test]
    fn probe_matches_target_failure_validates_outcome_and_signature() {
        let mut baseline = make_blocker_test_record("base-fail", 5);
        baseline.status = RunStatus::Fail;
        baseline.failure = Some(FailureInfo {
            kind: "assertion".into(),
            message: "java.lang.AssertionError: expected 1 got 2".into(),
            step: Some(5),
            thread: Some("T0".into()),
            location: None,
            deadlock: None,
            divergence: None,
        });

        let mut matching = baseline.clone();
        matching.failure.as_mut().unwrap().message =
            "AssertionError: expected 1 got 3".to_string();
        assert!(probe_matches_target_failure(&baseline, &matching));

        let mut wrong_exc = baseline.clone();
        wrong_exc.failure.as_mut().unwrap().message =
            "java.lang.NullPointerException: null".to_string();
        assert!(!probe_matches_target_failure(&baseline, &wrong_exc));

        let mut wrong_kind = baseline.clone();
        wrong_kind.failure.as_mut().unwrap().kind = "exception".to_string();
        assert!(!probe_matches_target_failure(&baseline, &wrong_kind));

        let mut harness = baseline.clone();
        harness.status = RunStatus::HarnessError;
        assert!(!probe_matches_target_failure(&baseline, &harness));

        let mut wall = baseline.clone();
        wall.status = RunStatus::Timeout;
        wall.failure.as_mut().unwrap().kind = "wall_timeout".to_string();
        assert!(!probe_matches_target_failure(&baseline, &wall));

        let mut unmanaged = baseline.clone();
        unmanaged.status = RunStatus::UnmanagedError;
        assert!(!probe_matches_target_failure(&baseline, &unmanaged));

        let mut budget = baseline.clone();
        budget.status = RunStatus::Timeout;
        budget.failure.as_mut().unwrap().kind = "step_budget_exhausted".to_string();
        assert!(!probe_matches_target_failure(&baseline, &budget));

        let mut missing_fail = baseline.clone();
        missing_fail.failure = None;
        assert!(!probe_matches_target_failure(&baseline, &missing_fail));

        let mut no_baseline_fail = baseline.clone();
        no_baseline_fail.failure = None;
        assert!(probe_matches_target_failure(&no_baseline_fail, &matching));
    }

    #[test]
    fn analyze_failure_never_returns_deciding_step_zero_on_invalid_or_non_matching_probes() {
        use crate::schema::WorkerResult;

        #[derive(Clone, Copy)]
        enum ProbeBehavior {
            HarnessError,
            WallTimeout,
            UnmanagedError,
            StepBudgetExhausted,
            AlternatingDivergenceUnmanaged,
            UnrelatedException,
            MatchingTargetFailure,
        }

        struct ProbeBehaviorAdapter {
            behavior: ProbeBehavior,
            fork_calls: AtomicUsize,
        }

        impl WorkerAdapter for ProbeBehaviorAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let events = vec![
                    CanonicalEvent {
                        step: 0,
                        t: 0,
                        tid: "T0".into(),
                        kind: EventKind::RunStart,
                        op: "start".into(),
                        loc: String::new(),
                        res: String::new(),
                        detail: String::new(),
                    },
                    CanonicalEvent {
                        step: 1,
                        t: 100,
                        tid: "T0".into(),
                        kind: EventKind::Step,
                        op: "work".into(),
                        loc: "App.java:10".into(),
                        res: String::new(),
                        detail: String::new(),
                    },
                    CanonicalEvent {
                        step: 2,
                        t: 200,
                        tid: "T1".into(),
                        kind: EventKind::Step,
                        op: "work".into(),
                        loc: "App.java:20".into(),
                        res: String::new(),
                        detail: String::new(),
                    },
                ];
                std::fs::write(run_dir.join("events.jsonl"), serialize_events(&events)?)?;

                let (status, kind, message) = match req.mode {
                    RunMode::Fork { .. } => {
                        let n = self.fork_calls.fetch_add(1, Ordering::SeqCst);
                        match self.behavior {
                            ProbeBehavior::HarnessError => (
                                RunStatus::HarnessError,
                                "harness_error",
                                "worker crashed before target",
                            ),
                            ProbeBehavior::WallTimeout => (
                                RunStatus::Timeout,
                                "wall_timeout",
                                "wall timeout exceeded 60000ms",
                            ),
                            ProbeBehavior::UnmanagedError => (
                                RunStatus::UnmanagedError,
                                "unmanaged",
                                "unmanaged thread detected",
                            ),
                            ProbeBehavior::StepBudgetExhausted => (
                                RunStatus::Timeout,
                                "step_budget_exhausted",
                                "max_steps exceeded (100)",
                            ),
                            ProbeBehavior::AlternatingDivergenceUnmanaged => {
                                if n % 2 == 0 {
                                    (
                                        RunStatus::Divergence,
                                        "divergence",
                                        "replay schedule diverged",
                                    )
                                } else {
                                    (
                                        RunStatus::UnmanagedError,
                                        "unmanaged",
                                        "unmanaged thread detected",
                                    )
                                }
                            }
                            ProbeBehavior::UnrelatedException => (
                                RunStatus::Fail,
                                "assertion",
                                "java.lang.NullPointerException: null dereference",
                            ),
                            ProbeBehavior::MatchingTargetFailure => (
                                RunStatus::Fail,
                                "assertion",
                                "java.lang.AssertionError: expected 1 got 99",
                            ),
                        }
                    }
                    _ => (
                        RunStatus::Fail,
                        "assertion",
                        "java.lang.AssertionError: expected 1 got 2",
                    ),
                };

                let result = WorkerResult {
                    status,
                    exit_code: 1,
                    steps: 2,
                    virtual_time_ns: 200,
                    event_count: Some(events.len() as u64),
                    event_hash: None,
                    failure: Some(FailureInfo {
                        kind: kind.to_string(),
                        message: message.to_string(),
                        step: Some(2),
                        thread: Some("T1".to_string()),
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
                    target_reached: Some(true),
                    target_name: None,
                    target_entry: Some(true),
                    assertion_entry: None,
                    causal_boundary_reached: None,
                    valid_completion: None,
                    first_blocker: None,
                    fault_telemetry: None,
                    instrumentation_gaps: None,
                };
                std::fs::write(
                    run_dir.join(".worker_result.json"),
                    serde_json::to_string(&result)?,
                )?;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), "true".to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let _env_lock = crate::runner::KEEP_PROBES_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let run_case = |behavior: ProbeBehavior| -> AnalysisResult {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().join("runs"));
            let adapter = ProbeBehaviorAdapter {
                behavior,
                fork_calls: AtomicUsize::new(0),
            };
            let base_req = make_blocker_template_req("com.example.ProbeTest#testIt");
            let fail_rec = execute_single_run(&store, &adapter, &base_req).unwrap();
            assert_eq!(fail_rec.status, RunStatus::Fail);
            let (_, fail_dir) = store.resolve_run(&fail_rec.run_id).unwrap();
            analyze_failure(&store, &adapter, &base_req, &fail_rec, &fail_dir, &[], Some(1))
                .unwrap()
        };

        for (label, behavior) in [
            ("harness_error", ProbeBehavior::HarnessError),
            ("wall_timeout", ProbeBehavior::WallTimeout),
            ("unmanaged_error", ProbeBehavior::UnmanagedError),
            ("step_budget_exhausted", ProbeBehavior::StepBudgetExhausted),
            (
                "alternating_divergence_unmanaged",
                ProbeBehavior::AlternatingDivergenceUnmanaged,
            ),
        ] {
            let res = run_case(behavior);
            assert_eq!(
                res.deciding_step, None,
                "{label} must never produce deciding_step == Some(0)"
            );
            assert_eq!(res.deciding_range, None, "{label}");
            assert_eq!(res.samples_executed, 3, "{label} should abort after 3 invalid probes");
            assert!(res.confidence_warning.is_some(), "{label}");
        }

        let unrelated = run_case(ProbeBehavior::UnrelatedException);
        assert_eq!(
            unrelated.deciding_step, None,
            "unrelated exception probes must never produce deciding_step == Some(0)"
        );
        assert_eq!(unrelated.deciding_range, None);
        assert!(unrelated.confidence_warning.is_some());

        let matching = run_case(ProbeBehavior::MatchingTargetFailure);
        assert_eq!(
            matching.deciding_step,
            Some(0),
            "matching TargetFailure probes across 24 samples must produce deciding_step == Some(0)"
        );
        assert_eq!(matching.samples_executed, CONFIRM_LO_SAMPLES);
    }

    #[test]
    fn f09_mock_worker_handles_u64_above_i64_max_and_parallel_wave_stops_after_first_pass() {
        let _env_lock = crate::runner::KEEP_PROBES_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let adapter = MockRaceAdapter;

        // Exercise MockRaceAdapter directly with u64 > i64::MAX seeds (both even and odd).
        let mut req = make_blocker_template_req("app.py::test_race");
        req.runtime = RuntimeKind::Python;
        req.mode = RunMode::Fork {
            parent_run_id: "parent".to_string(),
            parent_dir: dir.path().to_path_buf(),
            from_step: 2,
        };
        req.seed = u64::MAX - 1; // even -> pass
        let even_rec = execute_single_run(&store, &adapter, &req).unwrap();
        assert_eq!(even_rec.status, RunStatus::Pass);

        req.seed = u64::MAX; // odd -> fail
        let odd_rec = execute_single_run(&store, &adapter, &req).unwrap();
        assert_eq!(odd_rec.status, RunStatus::Fail);

        // Parallel wave where sample 0 is an eligible pass and samples 1..=3 are invalid
        // (Divergence): later wave samples must NOT count as invalid probes or abort analysis,
        // and their probe run dirs must still be cleaned up.
        struct PassFirstThenDivergenceAdapter;
        impl WorkerAdapter for PassFirstThenDivergenceAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                use crate::schema::WorkerResult;
                let is_fork = matches!(req.mode, RunMode::Fork { .. });
                let fork_step = match req.mode {
                    RunMode::Fork { from_step, .. } => from_step,
                    _ => 0,
                };
                let first_fork_seed = derive_seed(42, fork_step, 0);
                let events = vec![
                    CanonicalEvent {
                        step: 0,
                        t: 0,
                        tid: "T0".into(),
                        kind: EventKind::RunStart,
                        op: "start".into(),
                        loc: "".into(),
                        res: "".into(),
                        detail: "".into(),
                    },
                    CanonicalEvent {
                        step: 1,
                        t: 10,
                        tid: "T0".into(),
                        kind: EventKind::Step,
                        op: "line".into(),
                        loc: "app.py:10".into(),
                        res: "".into(),
                        detail: "".into(),
                    },
                    CanonicalEvent {
                        step: 2,
                        t: 20,
                        tid: "T1".into(),
                        kind: EventKind::MemWrite,
                        op: "write".into(),
                        loc: "app.py:20".into(),
                        res: "count".into(),
                        detail: "".into(),
                    },
                ];
                let jsonl = serialize_events(&events)?;
                std::fs::write(run_dir.join("events.jsonl"), jsonl)?;

                let result = if !is_fork || fork_step >= 2 {
                    WorkerResult {
                        status: RunStatus::Fail,
                        exit_code: 1,
                        steps: 2,
                        virtual_time_ns: 20,
                        event_count: Some(events.len() as u64),
                        event_hash: None,
                        failure: Some(FailureInfo {
                            kind: "assertion".to_string(),
                            message: "count mismatch".to_string(),
                            step: Some(2),
                            thread: Some("T1".to_string()),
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
                        target_reached: Some(true),
                        target_name: None,
                        target_entry: Some(true),
                        assertion_entry: None,
                        causal_boundary_reached: None,
                        valid_completion: None,
                        first_blocker: None,
                        fault_telemetry: None,
                        instrumentation_gaps: None,
                    }
                } else if req.seed == first_fork_seed {
                    WorkerResult {
                        status: RunStatus::Pass,
                        exit_code: 0,
                        steps: 2,
                        virtual_time_ns: 20,
                        event_count: Some(events.len() as u64),
                        event_hash: None,
                        failure: None,
                        first_concurrent_step: None,
                        last_concurrent_step: None,
                        had_unmanaged: false,
                        had_external_io: false,
                        replayable: Some(true),
                        unmanaged_threads_observed: None,
                        unmanaged_thread_names: None,
                        target_reached: Some(true),
                        target_name: None,
                        target_entry: Some(true),
                        assertion_entry: None,
                        causal_boundary_reached: None,
                        valid_completion: None,
                        first_blocker: None,
                        fault_telemetry: None,
                        instrumentation_gaps: None,
                    }
                } else {
                    WorkerResult {
                        status: RunStatus::Divergence,
                        exit_code: 1,
                        steps: 2,
                        virtual_time_ns: 20,
                        event_count: Some(events.len() as u64),
                        event_hash: None,
                        failure: Some(FailureInfo {
                            kind: "divergence".to_string(),
                            message: "replay diverged".to_string(),
                            step: Some(2),
                            thread: Some("T1".to_string()),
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
                        target_reached: Some(true),
                        target_name: None,
                        target_entry: Some(true),
                        assertion_entry: None,
                        causal_boundary_reached: None,
                        valid_completion: None,
                        first_blocker: None,
                        fault_telemetry: None,
                        instrumentation_gaps: None,
                    }
                };
                std::fs::write(
                    run_dir.join(".worker_result.json"),
                    serde_json::to_string(&result)?,
                )?;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), "true".to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().join("runs"));
        let mut base = make_blocker_template_req("app.py::test_race");
        base.seed = 42;
        let fail_rec = execute_single_run(&store2, &PassFirstThenDivergenceAdapter, &base).unwrap();
        let (_, fail_dir) = store2.resolve_run(&fail_rec.run_id).unwrap();

        let par_res = analyze_failure(
            &store2,
            &PassFirstThenDivergenceAdapter,
            &base,
            &fail_rec,
            &fail_dir,
            &[],
            Some(4),
        )
        .unwrap();
        assert_eq!(par_res.deciding_step, Some(2));
        assert_eq!(par_res.passing_fork_step, Some(1));
        assert!(par_res.passing_fork_run_id.is_some());
        // Only the original fail run and the retained passing_fork_run_id may remain on disk.
        let kept_dirs: Vec<String> = std::fs::read_dir(store2.root())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(kept_dirs.len(), 2, "expected only fail + kept pass fork, got {kept_dirs:?}");
    }
}
