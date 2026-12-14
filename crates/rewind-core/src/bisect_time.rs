//! Virtual-clock time-bomb binary search and epoch preset probing.

use crate::evidence::FailureFingerprint;
use crate::runner::{execute_single_run, RunMode, RunRequest, WorkerAdapter};
use crate::schema::{
    classify_outcome, ClockEpoch, OutcomeBreakdown, OutcomeClass, RunRecord, RunStatus, RuntimeKind,
};
use crate::sleep_sweep::EnvOverlayAdapter;
use crate::store::RunStore;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Millisecond threshold separating plain integer Unix seconds from Unix milliseconds.
const PLAIN_MILLIS_THRESHOLD: i64 = 100_000_000_000;

/// Canonical UTC epoch in milliseconds for a [`ClockEpoch`] preset.
pub fn clock_epoch_preset_ms(preset: ClockEpoch) -> i64 {
    match preset {
        ClockEpoch::Midnight => 1_781_567_999_500,
        ClockEpoch::LeapDay => 1_709_251_199_500,
        ClockEpoch::Y2038 => 2_147_483_646_500,
        // 500 ms before 2025-11-02T06:00:00Z (US Eastern fall-back in America/New_York: EDT -04:00 -> EST -05:00).
        ClockEpoch::Dst => 1_762_063_199_500,
    }
}

/// Parse an epoch timestamp from RFC3339, `YYYY-MM-DD`, `<N>ms`, `<N>s`, or integer seconds/millis.
pub fn parse_epoch_millis(raw: &str) -> Result<i64> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("empty epoch timestamp");
    }

    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.timestamp_millis());
    }

    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let dt = date
            .and_hms_opt(0, 0, 0)
            .context("invalid midnight timestamp")?
            .and_utc();
        return Ok(dt.timestamp_millis());
    }

    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Ok(ndt.and_utc().timestamp_millis());
        }
    }

    let lower = s.to_ascii_lowercase();
    if let Some(num_str) = lower.strip_suffix("ms") {
        let val = num_str
            .trim()
            .parse::<i64>()
            .with_context(|| format!("invalid millisecond epoch '{raw}'"))?;
        return Ok(val);
    }

    if let Some(num_str) = lower.strip_suffix('s') {
        let secs = num_str
            .trim()
            .parse::<i64>()
            .with_context(|| format!("invalid second epoch '{raw}'"))?;
        return secs
            .checked_mul(1000)
            .with_context(|| format!("epoch '{raw}' overflows i64 milliseconds"));
    }

    let integer = s
        .parse::<i64>()
        .with_context(|| format!("invalid epoch timestamp '{raw}'"))?;
    if integer.unsigned_abs() >= PLAIN_MILLIS_THRESHOLD as u64 {
        Ok(integer)
    } else {
        integer
            .checked_mul(1000)
            .with_context(|| format!("epoch '{raw}' overflows i64 milliseconds"))
    }
}

/// Format Unix epoch milliseconds as an ISO-8601 UTC string.
pub fn format_epoch_utc(epoch_ms: i64) -> String {
    match DateTime::<Utc>::from_timestamp_millis(epoch_ms) {
        Some(dt) => dt.to_rfc3339_opts(SecondsFormat::AutoSi, true),
        None => format!("{epoch_ms}ms"),
    }
}

/// Configuration for [`execute_bisect_time`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectTimeConfig {
    pub from_epoch_ms: i64,
    pub to_epoch_ms: i64,
    pub tolerance_ms: i64,
    pub probe_presets: bool,
    pub presets: Vec<ClockEpoch>,
}

impl Default for BisectTimeConfig {
    fn default() -> Self {
        Self {
            from_epoch_ms: 1_704_067_200_000, // 2024-01-01T00:00:00Z
            to_epoch_ms: 1_735_689_600_000,   // 2025-01-01T00:00:00Z
            tolerance_ms: 1_000,
            probe_presets: false,
            presets: Vec::new(),
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Result of probing a single [`ClockEpoch`] preset.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresetProbeResult {
    pub preset: ClockEpoch,
    pub epoch_ms: i64,
    pub epoch_utc: String,
    pub run_id: String,
    pub status: RunStatus,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pruned: bool,
}

/// Outcome verdict of a virtual-clock bisection run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BisectVerdict {
    #[default]
    Inconclusive,
    TransitionFound,
    AllPassed,
    AllFailed,
}

/// Summary report returned by [`execute_bisect_time`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BisectTimeReport {
    pub from_epoch_ms: i64,
    pub to_epoch_ms: i64,
    pub from_status: RunStatus,
    pub to_status: RunStatus,
    pub transition_found: bool,
    pub last_pass_epoch_ms: Option<i64>,
    pub last_pass_utc: Option<String>,
    pub first_fail_epoch_ms: Option<i64>,
    pub first_fail_utc: Option<String>,
    pub first_fail_run_id: Option<String>,
    pub probes_executed: usize,
    pub preset_results: Vec<PresetProbeResult>,
    #[serde(default)]
    pub verdict: BisectVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inconclusive_reason: Option<String>,
    #[serde(default)]
    pub outcome_breakdown: OutcomeBreakdown,
}

fn probe_at_epoch(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    epoch_ms: i64,
    preset: Option<ClockEpoch>,
) -> Result<RunRecord> {
    let mut req = template_req.clone();
    req.mode = RunMode::Check;
    req.pass_fast = false;
    req.no_cache = true;
    req.perturbations.clock_epoch = preset;
    req.perturbations.clock_epoch_ms = preset.is_none().then_some(epoch_ms);

    let epoch_ns = i128::from(epoch_ms) * 1_000_000;
    let mut env_overrides = vec![
        ("REWIND_CLOCK_EPOCH_MS".to_string(), epoch_ms.to_string()),
        ("REWIND_CLOCK_EPOCH_NS".to_string(), epoch_ns.to_string()),
        ("REWIND_VIRTUAL_EPOCH_MS".to_string(), epoch_ms.to_string()),
    ];
    if let Some(p) = preset {
        env_overrides.push((
            "REWIND_CLOCK_EPOCH_PRESET".to_string(),
            p.as_str().to_string(),
        ));
    }

    let overlay = EnvOverlayAdapter {
        inner: adapter,
        env_overrides,
    };
    execute_single_run(store, &overlay, &req)
}

fn defer_cleanup(deferred_cleanup: &mut Vec<String>, run_id: &str) {
    if !run_id.is_empty() && !deferred_cleanup.iter().any(|id| id == run_id) {
        deferred_cleanup.push(run_id.to_string());
    }
}

fn flush_deferred_cleanup(store: &RunStore, deferred_cleanup: &[String]) -> HashSet<String> {
    let mut deleted = HashSet::new();
    for run_id in deferred_cleanup {
        if store.delete_run(run_id).is_ok() {
            deleted.insert(run_id.clone());
        }
    }
    deleted
}

/// Execute a probe and classify its outcome via [`classify_outcome`]. If the outcome is not a
/// valid target run (`HarnessError`, `InstrumentationAbort`, `EnvironmentFailure`,
/// `TargetNotReached`, or `StepBudgetExhausted`), retry once before accepting the invalid result.
fn probe_with_retry<F>(
    deferred_cleanup: &mut Vec<String>,
    outcome_breakdown: &mut OutcomeBreakdown,
    probes_executed: &mut usize,
    mut run_probe: F,
) -> Result<(RunRecord, OutcomeClass)>
where
    F: FnMut() -> Result<RunRecord>,
{
    let rec = run_probe()?;
    *probes_executed += 1;
    let class = classify_outcome(&rec);
    outcome_breakdown.add_outcome(class);
    if class.is_valid_run() {
        return Ok((rec, class));
    }

    let first_id = rec.run_id.clone();
    let retry_rec = run_probe()?;
    *probes_executed += 1;
    let retry_class = classify_outcome(&retry_rec);
    outcome_breakdown.add_outcome(retry_class);
    defer_cleanup(deferred_cleanup, &first_id);
    if !retry_class.is_valid_run() {
        defer_cleanup(deferred_cleanup, &retry_rec.run_id);
    }
    Ok((retry_rec, retry_class))
}

fn matches_failure_signature(reference: Option<&FailureFingerprint>, rec: &RunRecord) -> bool {
    match (reference, FailureFingerprint::of(rec)) {
        (Some(want), Some(got)) => want.matches(&got),
        (None, _) => true,
        (Some(_), None) => false,
    }
}

/// Binary-search `[cfg.from_epoch_ms, cfg.to_epoch_ms]` to pinpoint a virtual-clock transition
/// within `cfg.tolerance_ms.max(1)`, retaining `first_fail_run_id` and cleaning up passing runs.
pub fn execute_bisect_time(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    cfg: &BisectTimeConfig,
) -> Result<BisectTimeReport> {
    let mut deferred_cleanup = Vec::new();
    let result = execute_bisect_time_inner(
        store,
        adapter,
        template_req,
        cfg,
        &mut deferred_cleanup,
    );
    let deleted = flush_deferred_cleanup(store, &deferred_cleanup);
    let mut report = result?;
    for preset in &mut report.preset_results {
        if !preset.run_id.is_empty() && deleted.contains(&preset.run_id) {
            preset.run_id.clear();
            preset.pruned = true;
        }
    }
    Ok(report)
}

fn execute_bisect_time_inner(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    cfg: &BisectTimeConfig,
    deferred_cleanup: &mut Vec<String>,
) -> Result<BisectTimeReport> {
    if cfg.from_epoch_ms > cfg.to_epoch_ms {
        bail!(
            "bisect-time invalid range: from ({}) > to ({})",
            cfg.from_epoch_ms,
            cfg.to_epoch_ms
        );
    }

    let tol = cfg.tolerance_ms.max(1);
    let mut probes_executed = 0usize;
    let mut preset_results = Vec::new();
    let mut outcome_breakdown = OutcomeBreakdown::default();
    let mut first_failing_preset: Option<(ClockEpoch, i64, String)> = None;
    let mut first_invalid_preset: Option<(ClockEpoch, i64, OutcomeClass)> = None;

    if cfg.probe_presets {
        let presets: Vec<ClockEpoch> = if cfg.presets.is_empty() {
            vec![
                ClockEpoch::Midnight,
                ClockEpoch::LeapDay,
                ClockEpoch::Y2038,
                ClockEpoch::Dst,
            ]
        } else {
            cfg.presets.clone()
        };
        for preset in presets {
            let epoch_ms = clock_epoch_preset_ms(preset);
            let (rec, class) = probe_with_retry(
                deferred_cleanup,
                &mut outcome_breakdown,
                &mut probes_executed,
                || probe_at_epoch(store, adapter, template_req, epoch_ms, Some(preset)),
            )?;
            let passed = class == OutcomeClass::TargetPass;
            if passed {
                defer_cleanup(deferred_cleanup, &rec.run_id);
            } else if class == OutcomeClass::TargetFailure {
                if first_failing_preset.is_none() {
                    first_failing_preset = Some((preset, epoch_ms, rec.run_id.clone()));
                }
            } else if first_invalid_preset.is_none() {
                first_invalid_preset = Some((preset, epoch_ms, class));
            }
            preset_results.push(PresetProbeResult {
                preset,
                epoch_ms,
                epoch_utc: format_epoch_utc(epoch_ms),
                run_id: rec.run_id,
                status: rec.status,
                passed,
                pruned: false,
            });
        }
    }

    let (from_rec, from_class) = probe_with_retry(
        deferred_cleanup,
        &mut outcome_breakdown,
        &mut probes_executed,
        || probe_at_epoch(store, adapter, template_req, cfg.from_epoch_ms, None),
    )?;
    let from_status = from_rec.status;

    if !from_class.is_valid_run() {
        return Ok(BisectTimeReport {
            from_epoch_ms: cfg.from_epoch_ms,
            to_epoch_ms: cfg.to_epoch_ms,
            from_status,
            to_status: from_status,
            transition_found: false,
            last_pass_epoch_ms: None,
            last_pass_utc: None,
            first_fail_epoch_ms: None,
            first_fail_utc: None,
            first_fail_run_id: None,
            probes_executed,
            preset_results,
            verdict: BisectVerdict::Inconclusive,
            inconclusive_reason: Some(format!(
                "endpoint probe at {} ({}ms) ended with {}",
                format_epoch_utc(cfg.from_epoch_ms),
                cfg.from_epoch_ms,
                from_class
            )),
            outcome_breakdown,
        });
    }

    if cfg.from_epoch_ms == cfg.to_epoch_ms {
        let passed = from_class == OutcomeClass::TargetPass;
        if passed {
            defer_cleanup(deferred_cleanup, &from_rec.run_id);
            if first_failing_preset.is_some() || first_invalid_preset.is_some() {
                let reason = match (&first_failing_preset, &first_invalid_preset) {
                    (Some((preset, ms, _)), Some((inv_preset, inv_ms, inv_cls))) => format!(
                        "requested preset {} ({}, {ms}ms) failed and preset {} ({}, {inv_ms}ms) ended with {inv_cls}, while endpoint {} ({}ms) passed",
                        preset.as_str(),
                        format_epoch_utc(*ms),
                        inv_preset.as_str(),
                        format_epoch_utc(*inv_ms),
                        format_epoch_utc(cfg.from_epoch_ms),
                        cfg.from_epoch_ms,
                    ),
                    (Some((preset, ms, _)), None) => format!(
                        "requested preset {} ({}, {ms}ms) failed while endpoint {} ({}ms) passed",
                        preset.as_str(),
                        format_epoch_utc(*ms),
                        format_epoch_utc(cfg.from_epoch_ms),
                        cfg.from_epoch_ms,
                    ),
                    (None, Some((inv_preset, inv_ms, inv_cls))) => format!(
                        "requested preset {} ({}, {inv_ms}ms) ended with {inv_cls} instead of a valid target pass",
                        inv_preset.as_str(),
                        format_epoch_utc(*inv_ms),
                    ),
                    (None, None) => unreachable!(),
                };
                return Ok(BisectTimeReport {
                    from_epoch_ms: cfg.from_epoch_ms,
                    to_epoch_ms: cfg.to_epoch_ms,
                    from_status,
                    to_status: from_status,
                    transition_found: false,
                    last_pass_epoch_ms: Some(cfg.from_epoch_ms),
                    last_pass_utc: Some(format_epoch_utc(cfg.from_epoch_ms)),
                    first_fail_epoch_ms: first_failing_preset.as_ref().map(|(_, ms, _)| *ms),
                    first_fail_utc: first_failing_preset
                        .as_ref()
                        .map(|(_, ms, _)| format_epoch_utc(*ms)),
                    first_fail_run_id: first_failing_preset.map(|(_, _, id)| id),
                    probes_executed,
                    preset_results,
                    verdict: BisectVerdict::Inconclusive,
                    inconclusive_reason: Some(reason),
                    outcome_breakdown,
                });
            }
            return Ok(BisectTimeReport {
                from_epoch_ms: cfg.from_epoch_ms,
                to_epoch_ms: cfg.to_epoch_ms,
                from_status,
                to_status: from_status,
                transition_found: false,
                last_pass_epoch_ms: Some(cfg.from_epoch_ms),
                last_pass_utc: Some(format_epoch_utc(cfg.from_epoch_ms)),
                first_fail_epoch_ms: None,
                first_fail_utc: None,
                first_fail_run_id: None,
                probes_executed,
                preset_results,
                verdict: BisectVerdict::AllPassed,
                inconclusive_reason: None,
                outcome_breakdown,
            });
        } else {
            return Ok(BisectTimeReport {
                from_epoch_ms: cfg.from_epoch_ms,
                to_epoch_ms: cfg.to_epoch_ms,
                from_status,
                to_status: from_status,
                transition_found: false,
                last_pass_epoch_ms: None,
                last_pass_utc: None,
                first_fail_epoch_ms: Some(cfg.from_epoch_ms),
                first_fail_utc: Some(format_epoch_utc(cfg.from_epoch_ms)),
                first_fail_run_id: Some(from_rec.run_id),
                probes_executed,
                preset_results,
                verdict: BisectVerdict::AllFailed,
                inconclusive_reason: None,
                outcome_breakdown,
            });
        }
    }

    let (to_rec, to_class) = probe_with_retry(
        deferred_cleanup,
        &mut outcome_breakdown,
        &mut probes_executed,
        || probe_at_epoch(store, adapter, template_req, cfg.to_epoch_ms, None),
    )?;
    let to_status = to_rec.status;

    if !to_class.is_valid_run() {
        let from_pass = from_class == OutcomeClass::TargetPass;
        let first_fail_run_id = if from_pass {
            defer_cleanup(deferred_cleanup, &from_rec.run_id);
            None
        } else {
            Some(from_rec.run_id)
        };
        return Ok(BisectTimeReport {
            from_epoch_ms: cfg.from_epoch_ms,
            to_epoch_ms: cfg.to_epoch_ms,
            from_status,
            to_status,
            transition_found: false,
            last_pass_epoch_ms: from_pass.then_some(cfg.from_epoch_ms),
            last_pass_utc: from_pass.then(|| format_epoch_utc(cfg.from_epoch_ms)),
            first_fail_epoch_ms: (!from_pass).then_some(cfg.from_epoch_ms),
            first_fail_utc: (!from_pass).then(|| format_epoch_utc(cfg.from_epoch_ms)),
            first_fail_run_id,
            probes_executed,
            preset_results,
            verdict: BisectVerdict::Inconclusive,
            inconclusive_reason: Some(format!(
                "endpoint probe at {} ({}ms) ended with {}",
                format_epoch_utc(cfg.to_epoch_ms),
                cfg.to_epoch_ms,
                to_class
            )),
            outcome_breakdown,
        });
    }

    if from_class == to_class {
        if from_class == OutcomeClass::TargetPass {
            defer_cleanup(deferred_cleanup, &from_rec.run_id);
            defer_cleanup(deferred_cleanup, &to_rec.run_id);
            if first_failing_preset.is_some() || first_invalid_preset.is_some() {
                let reason = match (&first_failing_preset, &first_invalid_preset) {
                    (Some((preset, ms, _)), Some((inv_preset, inv_ms, inv_cls))) => format!(
                        "requested preset {} ({}, {ms}ms) failed and preset {} ({}, {inv_ms}ms) ended with {inv_cls}, while range [{} .. {}] passed",
                        preset.as_str(),
                        format_epoch_utc(*ms),
                        inv_preset.as_str(),
                        format_epoch_utc(*inv_ms),
                        format_epoch_utc(cfg.from_epoch_ms),
                        format_epoch_utc(cfg.to_epoch_ms),
                    ),
                    (Some((preset, ms, _)), None) => format!(
                        "requested preset {} ({}, {ms}ms) failed while range [{} .. {}] passed",
                        preset.as_str(),
                        format_epoch_utc(*ms),
                        format_epoch_utc(cfg.from_epoch_ms),
                        format_epoch_utc(cfg.to_epoch_ms),
                    ),
                    (None, Some((inv_preset, inv_ms, inv_cls))) => format!(
                        "requested preset {} ({}, {inv_ms}ms) ended with {inv_cls} instead of a valid target pass",
                        inv_preset.as_str(),
                        format_epoch_utc(*inv_ms),
                    ),
                    (None, None) => unreachable!(),
                };
                return Ok(BisectTimeReport {
                    from_epoch_ms: cfg.from_epoch_ms,
                    to_epoch_ms: cfg.to_epoch_ms,
                    from_status,
                    to_status,
                    transition_found: false,
                    last_pass_epoch_ms: Some(cfg.to_epoch_ms),
                    last_pass_utc: Some(format_epoch_utc(cfg.to_epoch_ms)),
                    first_fail_epoch_ms: first_failing_preset.as_ref().map(|(_, ms, _)| *ms),
                    first_fail_utc: first_failing_preset
                        .as_ref()
                        .map(|(_, ms, _)| format_epoch_utc(*ms)),
                    first_fail_run_id: first_failing_preset.map(|(_, _, id)| id),
                    probes_executed,
                    preset_results,
                    verdict: BisectVerdict::Inconclusive,
                    inconclusive_reason: Some(reason),
                    outcome_breakdown,
                });
            }
            return Ok(BisectTimeReport {
                from_epoch_ms: cfg.from_epoch_ms,
                to_epoch_ms: cfg.to_epoch_ms,
                from_status,
                to_status,
                transition_found: false,
                last_pass_epoch_ms: Some(cfg.to_epoch_ms),
                last_pass_utc: Some(format_epoch_utc(cfg.to_epoch_ms)),
                first_fail_epoch_ms: None,
                first_fail_utc: None,
                first_fail_run_id: None,
                probes_executed,
                preset_results,
                verdict: BisectVerdict::AllPassed,
                inconclusive_reason: None,
                outcome_breakdown,
            });
        } else {
            let from_fp = FailureFingerprint::of(&from_rec);
            let same_sig = matches_failure_signature(from_fp.as_ref(), &to_rec);
            defer_cleanup(deferred_cleanup, &to_rec.run_id);
            return Ok(BisectTimeReport {
                from_epoch_ms: cfg.from_epoch_ms,
                to_epoch_ms: cfg.to_epoch_ms,
                from_status,
                to_status,
                transition_found: false,
                last_pass_epoch_ms: None,
                last_pass_utc: None,
                first_fail_epoch_ms: Some(cfg.from_epoch_ms),
                first_fail_utc: Some(format_epoch_utc(cfg.from_epoch_ms)),
                first_fail_run_id: Some(from_rec.run_id),
                probes_executed,
                preset_results,
                verdict: if same_sig {
                    BisectVerdict::AllFailed
                } else {
                    BisectVerdict::Inconclusive
                },
                inconclusive_reason: (!same_sig).then(|| {
                    "both endpoint probes failed with different failure signatures".to_string()
                }),
                outcome_breakdown,
            });
        }
    }

    let mut lo = cfg.from_epoch_ms;
    let mut hi = cfg.to_epoch_ms;

    if from_class == OutcomeClass::TargetPass && to_class == OutcomeClass::TargetFailure {
        defer_cleanup(deferred_cleanup, &from_rec.run_id);
        let ref_fp = FailureFingerprint::of(&to_rec);
        let mut fail_run_id = to_rec.run_id;

        while (hi as i128 - lo as i128) > tol as i128 {
            let mid = (lo as i128 + (hi as i128 - lo as i128) / 2) as i64;
            if mid == lo || mid == hi {
                break;
            }
            let (mid_rec, mid_class) = probe_with_retry(
                deferred_cleanup,
                &mut outcome_breakdown,
                &mut probes_executed,
                || probe_at_epoch(store, adapter, template_req, mid, None),
            )?;
            if mid_class == OutcomeClass::TargetPass {
                defer_cleanup(deferred_cleanup, &mid_rec.run_id);
                lo = mid;
            } else if mid_class == OutcomeClass::TargetFailure
                && matches_failure_signature(ref_fp.as_ref(), &mid_rec)
            {
                defer_cleanup(deferred_cleanup, &fail_run_id);
                fail_run_id = mid_rec.run_id;
                hi = mid;
            } else {
                if mid_class == OutcomeClass::TargetFailure {
                    defer_cleanup(deferred_cleanup, &mid_rec.run_id);
                }
                let reason = if mid_class == OutcomeClass::TargetFailure {
                    format!(
                        "probe at {} ({mid}ms) failed with a different failure signature than the target failure",
                        format_epoch_utc(mid)
                    )
                } else {
                    format!(
                        "probe at {} ({mid}ms) ended with {} instead of a valid target outcome",
                        format_epoch_utc(mid),
                        mid_class
                    )
                };
                return Ok(BisectTimeReport {
                    from_epoch_ms: cfg.from_epoch_ms,
                    to_epoch_ms: cfg.to_epoch_ms,
                    from_status,
                    to_status,
                    transition_found: false,
                    last_pass_epoch_ms: Some(lo),
                    last_pass_utc: Some(format_epoch_utc(lo)),
                    first_fail_epoch_ms: Some(hi),
                    first_fail_utc: Some(format_epoch_utc(hi)),
                    first_fail_run_id: Some(fail_run_id),
                    probes_executed,
                    preset_results,
                    verdict: BisectVerdict::Inconclusive,
                    inconclusive_reason: Some(reason),
                    outcome_breakdown,
                });
            }
        }

        return Ok(BisectTimeReport {
            from_epoch_ms: cfg.from_epoch_ms,
            to_epoch_ms: cfg.to_epoch_ms,
            from_status,
            to_status,
            transition_found: true,
            last_pass_epoch_ms: Some(lo),
            last_pass_utc: Some(format_epoch_utc(lo)),
            first_fail_epoch_ms: Some(hi),
            first_fail_utc: Some(format_epoch_utc(hi)),
            first_fail_run_id: Some(fail_run_id),
            probes_executed,
            preset_results,
            verdict: BisectVerdict::TransitionFound,
            inconclusive_reason: None,
            outcome_breakdown,
        });
    }

    // Reverse transition: `from` fails and `to` passes.
    defer_cleanup(deferred_cleanup, &to_rec.run_id);
    let ref_fp = FailureFingerprint::of(&from_rec);
    let mut fail_run_id = from_rec.run_id;
    while (hi as i128 - lo as i128) > tol as i128 {
        let mid = (lo as i128 + (hi as i128 - lo as i128) / 2) as i64;
        if mid == lo || mid == hi {
            break;
        }
        let (mid_rec, mid_class) = probe_with_retry(
            deferred_cleanup,
            &mut outcome_breakdown,
            &mut probes_executed,
            || probe_at_epoch(store, adapter, template_req, mid, None),
        )?;
        if mid_class == OutcomeClass::TargetPass {
            defer_cleanup(deferred_cleanup, &mid_rec.run_id);
            hi = mid;
        } else if mid_class == OutcomeClass::TargetFailure
            && matches_failure_signature(ref_fp.as_ref(), &mid_rec)
        {
            defer_cleanup(deferred_cleanup, &fail_run_id);
            fail_run_id = mid_rec.run_id;
            lo = mid;
        } else {
            if mid_class == OutcomeClass::TargetFailure {
                defer_cleanup(deferred_cleanup, &mid_rec.run_id);
            }
            let reason = if mid_class == OutcomeClass::TargetFailure {
                format!(
                    "probe at {} ({mid}ms) failed with a different failure signature than the target failure",
                    format_epoch_utc(mid)
                )
            } else {
                format!(
                    "probe at {} ({mid}ms) ended with {} instead of a valid target outcome",
                    format_epoch_utc(mid),
                    mid_class
                )
            };
            return Ok(BisectTimeReport {
                from_epoch_ms: cfg.from_epoch_ms,
                to_epoch_ms: cfg.to_epoch_ms,
                from_status,
                to_status,
                transition_found: false,
                last_pass_epoch_ms: Some(hi),
                last_pass_utc: Some(format_epoch_utc(hi)),
                first_fail_epoch_ms: Some(lo),
                first_fail_utc: Some(format_epoch_utc(lo)),
                first_fail_run_id: Some(fail_run_id),
                probes_executed,
                preset_results,
                verdict: BisectVerdict::Inconclusive,
                inconclusive_reason: Some(reason),
                outcome_breakdown,
            });
        }
    }

    Ok(BisectTimeReport {
        from_epoch_ms: cfg.from_epoch_ms,
        to_epoch_ms: cfg.to_epoch_ms,
        from_status,
        to_status,
        transition_found: true,
        last_pass_epoch_ms: Some(hi),
        last_pass_utc: Some(format_epoch_utc(hi)),
        first_fail_epoch_ms: Some(lo),
        first_fail_utc: Some(format_epoch_utc(lo)),
        first_fail_run_id: Some(fail_run_id),
        probes_executed,
        preset_results,
        verdict: BisectVerdict::TransitionFound,
        inconclusive_reason: None,
        outcome_breakdown,
    })
}

/// Configuration for [`execute_queue_delay_bisect`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueDelayBisectConfig {
    pub min_delay_ms: u64,
    pub max_delay_ms: u64,
    pub tolerance_ms: u64,
}

impl Default for QueueDelayBisectConfig {
    fn default() -> Self {
        Self {
            min_delay_ms: 0,
            max_delay_ms: 5_000,
            tolerance_ms: 1,
        }
    }
}

/// Summary report returned by [`execute_queue_delay_bisect`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueDelayBisectReport {
    pub min_delay_ms: u64,
    pub max_delay_ms: u64,
    pub min_status: RunStatus,
    pub max_status: RunStatus,
    pub transition_found: bool,
    pub last_pass_delay_ms: Option<u64>,
    pub first_fail_delay_ms: Option<u64>,
    pub smallest_flip_delay_ms: Option<u64>,
    pub first_fail_run_id: Option<String>,
    pub flip_run_id: Option<String>,
    pub probes_executed: usize,
    #[serde(default)]
    pub verdict: BisectVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inconclusive_reason: Option<String>,
}

fn probe_at_queue_delay(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    delay_ms: u64,
) -> Result<RunRecord> {
    let mut req = template_req.clone();
    req.mode = RunMode::Check;
    req.pass_fast = false;
    req.no_cache = true;
    req.perturbations.queue_delay_max_ms = Some(delay_ms);

    let overlay = EnvOverlayAdapter {
        inner: adapter,
        env_overrides: vec![("REWIND_QUEUE_DELAY_MAX_MS".to_string(), delay_ms.to_string())],
    };
    execute_single_run(store, &overlay, &req)
}

/// Binary-search `[cfg.min_delay_ms, cfg.max_delay_ms]` to pinpoint the smallest queue-delay
/// threshold where the test outcome flips within `cfg.tolerance_ms.max(1)`.
pub fn execute_queue_delay_bisect(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    cfg: &QueueDelayBisectConfig,
) -> Result<QueueDelayBisectReport> {
    if template_req.runtime != RuntimeKind::Jvm {
        bail!(
            "queue-delay bisection (--queue-delay / --sweep-queue-delay) is only supported for the JVM runtime (got {}); Python queue-delay injection is not supported",
            template_req.runtime
        );
    }
    let mut deferred_cleanup = Vec::new();
    let result = execute_queue_delay_bisect_inner(
        store,
        adapter,
        template_req,
        cfg,
        &mut deferred_cleanup,
    );
    let _ = flush_deferred_cleanup(store, &deferred_cleanup);
    result
}

fn execute_queue_delay_bisect_inner(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    cfg: &QueueDelayBisectConfig,
    deferred_cleanup: &mut Vec<String>,
) -> Result<QueueDelayBisectReport> {
    if cfg.min_delay_ms > cfg.max_delay_ms {
        bail!(
            "queue-delay bisect invalid range: min ({}) > max ({})",
            cfg.min_delay_ms,
            cfg.max_delay_ms
        );
    }

    let tol = cfg.tolerance_ms.max(1);
    let mut probes_executed = 0usize;
    let mut outcome_breakdown = OutcomeBreakdown::default();

    let (min_rec, min_class) = probe_with_retry(
        deferred_cleanup,
        &mut outcome_breakdown,
        &mut probes_executed,
        || probe_at_queue_delay(store, adapter, template_req, cfg.min_delay_ms),
    )?;
    let min_status = min_rec.status;

    if !min_class.is_valid_run() {
        return Ok(QueueDelayBisectReport {
            min_delay_ms: cfg.min_delay_ms,
            max_delay_ms: cfg.max_delay_ms,
            min_status,
            max_status: min_status,
            transition_found: false,
            last_pass_delay_ms: None,
            first_fail_delay_ms: None,
            smallest_flip_delay_ms: None,
            first_fail_run_id: None,
            flip_run_id: None,
            probes_executed,
            verdict: BisectVerdict::Inconclusive,
            inconclusive_reason: Some(format!(
                "endpoint probe at {}ms ended with {}",
                cfg.min_delay_ms, min_class
            )),
        });
    }

    if cfg.min_delay_ms == cfg.max_delay_ms {
        let passed = min_class == OutcomeClass::TargetPass;
        let (verdict, first_fail_run_id) = if passed {
            defer_cleanup(deferred_cleanup, &min_rec.run_id);
            (BisectVerdict::AllPassed, None)
        } else {
            (BisectVerdict::AllFailed, Some(min_rec.run_id))
        };
        return Ok(QueueDelayBisectReport {
            min_delay_ms: cfg.min_delay_ms,
            max_delay_ms: cfg.max_delay_ms,
            min_status,
            max_status: min_status,
            transition_found: false,
            last_pass_delay_ms: passed.then_some(cfg.min_delay_ms),
            first_fail_delay_ms: (!passed).then_some(cfg.min_delay_ms),
            smallest_flip_delay_ms: None,
            first_fail_run_id,
            flip_run_id: None,
            probes_executed,
            verdict,
            inconclusive_reason: None,
        });
    }

    let (max_rec, max_class) = probe_with_retry(
        deferred_cleanup,
        &mut outcome_breakdown,
        &mut probes_executed,
        || probe_at_queue_delay(store, adapter, template_req, cfg.max_delay_ms),
    )?;
    let max_status = max_rec.status;

    if !max_class.is_valid_run() {
        let min_pass = min_class == OutcomeClass::TargetPass;
        let first_fail_run_id = if min_pass {
            defer_cleanup(deferred_cleanup, &min_rec.run_id);
            None
        } else {
            Some(min_rec.run_id)
        };
        return Ok(QueueDelayBisectReport {
            min_delay_ms: cfg.min_delay_ms,
            max_delay_ms: cfg.max_delay_ms,
            min_status,
            max_status,
            transition_found: false,
            last_pass_delay_ms: min_pass.then_some(cfg.min_delay_ms),
            first_fail_delay_ms: (!min_pass).then_some(cfg.min_delay_ms),
            smallest_flip_delay_ms: None,
            first_fail_run_id,
            flip_run_id: None,
            probes_executed,
            verdict: BisectVerdict::Inconclusive,
            inconclusive_reason: Some(format!(
                "endpoint probe at {}ms ended with {}",
                cfg.max_delay_ms, max_class
            )),
        });
    }

    if min_class == max_class {
        if min_class == OutcomeClass::TargetPass {
            defer_cleanup(deferred_cleanup, &min_rec.run_id);
            defer_cleanup(deferred_cleanup, &max_rec.run_id);
            return Ok(QueueDelayBisectReport {
                min_delay_ms: cfg.min_delay_ms,
                max_delay_ms: cfg.max_delay_ms,
                min_status,
                max_status,
                transition_found: false,
                last_pass_delay_ms: Some(cfg.max_delay_ms),
                first_fail_delay_ms: None,
                smallest_flip_delay_ms: None,
                first_fail_run_id: None,
                flip_run_id: None,
                probes_executed,
                verdict: BisectVerdict::AllPassed,
                inconclusive_reason: None,
            });
        } else {
            let min_fp = FailureFingerprint::of(&min_rec);
            let same_sig = matches_failure_signature(min_fp.as_ref(), &max_rec);
            defer_cleanup(deferred_cleanup, &max_rec.run_id);
            return Ok(QueueDelayBisectReport {
                min_delay_ms: cfg.min_delay_ms,
                max_delay_ms: cfg.max_delay_ms,
                min_status,
                max_status,
                transition_found: false,
                last_pass_delay_ms: None,
                first_fail_delay_ms: Some(cfg.min_delay_ms),
                smallest_flip_delay_ms: None,
                first_fail_run_id: Some(min_rec.run_id),
                flip_run_id: None,
                probes_executed,
                verdict: if same_sig {
                    BisectVerdict::AllFailed
                } else {
                    BisectVerdict::Inconclusive
                },
                inconclusive_reason: (!same_sig).then(|| {
                    "both endpoint probes failed with different failure signatures".to_string()
                }),
            });
        }
    }

    let mut lo = cfg.min_delay_ms;
    let mut hi = cfg.max_delay_ms;

    if min_class == OutcomeClass::TargetPass && max_class == OutcomeClass::TargetFailure {
        defer_cleanup(deferred_cleanup, &min_rec.run_id);
        let ref_fp = FailureFingerprint::of(&max_rec);
        let mut fail_run_id = max_rec.run_id;

        while (hi as u128 - lo as u128) > tol as u128 {
            let mid = (lo as u128 + (hi as u128 - lo as u128) / 2) as u64;
            if mid == lo || mid == hi {
                break;
            }
            let (mid_rec, mid_class) = probe_with_retry(
                deferred_cleanup,
                &mut outcome_breakdown,
                &mut probes_executed,
                || probe_at_queue_delay(store, adapter, template_req, mid),
            )?;
            if mid_class == OutcomeClass::TargetPass {
                defer_cleanup(deferred_cleanup, &mid_rec.run_id);
                lo = mid;
            } else if mid_class == OutcomeClass::TargetFailure
                && matches_failure_signature(ref_fp.as_ref(), &mid_rec)
            {
                defer_cleanup(deferred_cleanup, &fail_run_id);
                fail_run_id = mid_rec.run_id;
                hi = mid;
            } else {
                if mid_class == OutcomeClass::TargetFailure {
                    defer_cleanup(deferred_cleanup, &mid_rec.run_id);
                }
                let reason = if mid_class == OutcomeClass::TargetFailure {
                    format!(
                        "probe at {mid}ms failed with a different failure signature than the target failure"
                    )
                } else {
                    format!(
                        "probe at {mid}ms ended with {mid_class} instead of a valid target outcome"
                    )
                };
                return Ok(QueueDelayBisectReport {
                    min_delay_ms: cfg.min_delay_ms,
                    max_delay_ms: cfg.max_delay_ms,
                    min_status,
                    max_status,
                    transition_found: false,
                    last_pass_delay_ms: Some(lo),
                    first_fail_delay_ms: Some(hi),
                    smallest_flip_delay_ms: None,
                    first_fail_run_id: Some(fail_run_id),
                    flip_run_id: None,
                    probes_executed,
                    verdict: BisectVerdict::Inconclusive,
                    inconclusive_reason: Some(reason),
                });
            }
        }

        return Ok(QueueDelayBisectReport {
            min_delay_ms: cfg.min_delay_ms,
            max_delay_ms: cfg.max_delay_ms,
            min_status,
            max_status,
            transition_found: true,
            last_pass_delay_ms: Some(lo),
            first_fail_delay_ms: Some(hi),
            smallest_flip_delay_ms: Some(hi),
            first_fail_run_id: Some(fail_run_id.clone()),
            flip_run_id: Some(fail_run_id),
            probes_executed,
            verdict: BisectVerdict::TransitionFound,
            inconclusive_reason: None,
        });
    }

    // Reverse transition: `min_delay_ms` fails and `max_delay_ms` passes.
    let ref_fp = FailureFingerprint::of(&min_rec);
    let mut fail_run_id = min_rec.run_id;
    let mut pass_run_id = max_rec.run_id;
    while (hi as u128 - lo as u128) > tol as u128 {
        let mid = (lo as u128 + (hi as u128 - lo as u128) / 2) as u64;
        if mid == lo || mid == hi {
            break;
        }
        let (mid_rec, mid_class) = probe_with_retry(
            deferred_cleanup,
            &mut outcome_breakdown,
            &mut probes_executed,
            || probe_at_queue_delay(store, adapter, template_req, mid),
        )?;
        if mid_class == OutcomeClass::TargetPass {
            defer_cleanup(deferred_cleanup, &pass_run_id);
            pass_run_id = mid_rec.run_id;
            hi = mid;
        } else if mid_class == OutcomeClass::TargetFailure
            && matches_failure_signature(ref_fp.as_ref(), &mid_rec)
        {
            defer_cleanup(deferred_cleanup, &fail_run_id);
            fail_run_id = mid_rec.run_id;
            lo = mid;
        } else {
            if mid_class == OutcomeClass::TargetFailure {
                defer_cleanup(deferred_cleanup, &mid_rec.run_id);
            }
            let reason = if mid_class == OutcomeClass::TargetFailure {
                format!(
                    "probe at {mid}ms failed with a different failure signature than the target failure"
                )
            } else {
                format!(
                    "probe at {mid}ms ended with {mid_class} instead of a valid target outcome"
                )
            };
            return Ok(QueueDelayBisectReport {
                min_delay_ms: cfg.min_delay_ms,
                max_delay_ms: cfg.max_delay_ms,
                min_status,
                max_status,
                transition_found: false,
                last_pass_delay_ms: Some(hi),
                first_fail_delay_ms: Some(lo),
                smallest_flip_delay_ms: None,
                first_fail_run_id: Some(fail_run_id),
                flip_run_id: None,
                probes_executed,
                verdict: BisectVerdict::Inconclusive,
                inconclusive_reason: Some(reason),
            });
        }
    }

    Ok(QueueDelayBisectReport {
        min_delay_ms: cfg.min_delay_ms,
        max_delay_ms: cfg.max_delay_ms,
        min_status,
        max_status,
        transition_found: true,
        last_pass_delay_ms: Some(hi),
        first_fail_delay_ms: Some(lo),
        smallest_flip_delay_ms: Some(hi),
        first_fail_run_id: Some(fail_run_id),
        flip_run_id: Some(pass_run_id),
        probes_executed,
        verdict: BisectVerdict::TransitionFound,
        inconclusive_reason: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::WorkerCommand;
    use crate::schema::{
        PerturbationConfig, RuntimeKind, StrategyKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE,
        DEFAULT_VIRTUAL_CPUS,
    };
    use std::path::Path;
    use tempfile::tempdir;

    struct TimeBombMockAdapter {
        bomb_epoch_ms: i64,
    }

    impl WorkerAdapter for TimeBombMockAdapter {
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
epoch_ms="${{REWIND_CLOCK_EPOCH_MS:-0}}"

cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"epoch=$epoch_ms"}}
EOF

if [ "$epoch_ms" -ge "{bomb}" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"expired cert at $epoch_ms","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}
EOF
  exit 0
fi
"#,
                bomb = self.bomb_epoch_ms
            );

            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    fn base_req() -> RunRequest {
        RunRequest {
            runtime: RuntimeKind::Python,
            target: "tests/test_cert.py::test_valid".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 2,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:time".to_string(),
            runtime_version: "3.12".to_string(),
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
            no_cache: true,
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

    fn jvm_req() -> RunRequest {
        let mut req = base_req();
        req.runtime = RuntimeKind::Jvm;
        req.target = "com.example.AsyncTest#testRace".to_string();
        req.runtime_version = "21".to_string();
        req.target_kind = "junit".to_string();
        req.preempt_on = "sync".to_string();
        req
    }

    #[test]
    fn parse_and_format_epoch_millis_variants() {
        assert_eq!(
            parse_epoch_millis("2024-02-29").unwrap(),
            1_709_164_800_000
        );
        assert_eq!(
            parse_epoch_millis("2024-02-29T12:30:00Z").unwrap(),
            1_709_209_800_000
        );
        assert_eq!(parse_epoch_millis("1709164800s").unwrap(), 1_709_164_800_000);
        assert_eq!(
            parse_epoch_millis("1709164800123ms").unwrap(),
            1_709_164_800_123
        );
        assert_eq!(parse_epoch_millis("1709164800").unwrap(), 1_709_164_800_000);
        assert_eq!(
            parse_epoch_millis("1709164800500").unwrap(),
            1_709_164_800_500
        );
        assert_eq!(format_epoch_utc(1_709_164_800_000), "2024-02-29T00:00:00Z");
        assert_eq!(
            format_epoch_utc(1_709_164_800_500),
            "2024-02-29T00:00:00.500Z"
        );
        assert!(parse_epoch_millis("   ").is_err());
    }

    #[test]
    fn bisect_time_pinpoints_exact_date_transition_and_cleans_passing_runs() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let from_ms = parse_epoch_millis("2024-02-01").unwrap();
        let bomb_ms = parse_epoch_millis("2024-02-29").unwrap();
        let to_ms = parse_epoch_millis("2024-04-01").unwrap();

        let cfg = BisectTimeConfig {
            from_epoch_ms: from_ms,
            to_epoch_ms: to_ms,
            tolerance_ms: 1,
            probe_presets: true,
            presets: vec![ClockEpoch::Midnight, ClockEpoch::LeapDay],
        };

        let report =
            execute_bisect_time(&store, &TimeBombMockAdapter { bomb_epoch_ms: bomb_ms }, &base_req(), &cfg)
                .unwrap();

        assert!(report.transition_found);
        assert_eq!(report.from_status, RunStatus::Pass);
        assert_eq!(report.to_status, RunStatus::Fail);
        assert_eq!(report.first_fail_epoch_ms, Some(bomb_ms));
        assert_eq!(report.last_pass_epoch_ms, Some(bomb_ms - 1));
        assert_eq!(report.first_fail_utc.as_deref(), Some("2024-02-29T00:00:00Z"));
        assert!(report.first_fail_run_id.is_some());

        // Presets: Midnight (2026) and LeapDay (2024-02-29T23:59:59.500Z) are both >= bomb_ms.
        assert_eq!(report.preset_results.len(), 2);
        assert!(report.preset_results.iter().all(|p| !p.passed));

        // Only the 2 failing preset runs + the final first_fail_run_id remain on disk.
        let retained = store.list_runs(None, None, 0).unwrap();
        assert_eq!(retained.len(), 3);
        assert!(retained
            .iter()
            .any(|r| Some(&r.run_id) == report.first_fail_run_id.as_ref()));
    }

    struct QueueDelayThresholdAdapter {
        threshold_ms: u64,
        fail_above_threshold: bool,
    }

    impl WorkerAdapter for QueueDelayThresholdAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let cmp = if self.fail_above_threshold { "-ge" } else { "-lt" };
            let script = format!(
                r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
delay_ms="${{REWIND_QUEUE_DELAY_MAX_MS:-0}}"

cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"delay=$delay_ms"}}
EOF

if [ "$delay_ms" {cmp} "{thresh}" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"queue delay failure at $delay_ms","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
  exit 1
else
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}
EOF
  exit 0
fi
"#,
                cmp = cmp,
                thresh = self.threshold_ms,
            );
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn queue_delay_bisect_pinpoints_forward_threshold_and_cleans_passing_runs() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let adapter = QueueDelayThresholdAdapter {
            threshold_ms: 350,
            fail_above_threshold: true,
        };
        let cfg = QueueDelayBisectConfig {
            min_delay_ms: 0,
            max_delay_ms: 1000,
            tolerance_ms: 1,
        };
        let report = execute_queue_delay_bisect(&store, &adapter, &jvm_req(), &cfg).unwrap();
        assert!(report.transition_found);
        assert_eq!(report.min_status, RunStatus::Pass);
        assert_eq!(report.max_status, RunStatus::Fail);
        assert_eq!(report.last_pass_delay_ms, Some(349));
        assert_eq!(report.first_fail_delay_ms, Some(350));
        assert_eq!(report.smallest_flip_delay_ms, Some(350));
        assert!(report.first_fail_run_id.is_some());
        assert_eq!(report.flip_run_id, report.first_fail_run_id);

        let retained = store.list_runs(None, None, 0).unwrap();
        assert_eq!(retained.len(), 1);
        assert_eq!(Some(&retained[0].run_id), report.flip_run_id.as_ref());
    }

    #[test]
    fn queue_delay_bisect_pinpoints_reverse_threshold() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let adapter = QueueDelayThresholdAdapter {
            threshold_ms: 275,
            fail_above_threshold: false,
        };
        let cfg = QueueDelayBisectConfig {
            min_delay_ms: 0,
            max_delay_ms: 1000,
            tolerance_ms: 1,
        };
        let report = execute_queue_delay_bisect(&store, &adapter, &jvm_req(), &cfg).unwrap();
        assert!(report.transition_found);
        assert_eq!(report.min_status, RunStatus::Fail);
        assert_eq!(report.max_status, RunStatus::Pass);
        assert_eq!(report.first_fail_delay_ms, Some(274));
        assert_eq!(report.last_pass_delay_ms, Some(275));
        assert_eq!(report.smallest_flip_delay_ms, Some(275));
        assert!(report.first_fail_run_id.is_some());
        assert!(report.flip_run_id.is_some());
        assert!(store.resolve_run(report.flip_run_id.as_ref().unwrap()).is_ok());
        assert!(store
            .resolve_run(report.first_fail_run_id.as_ref().unwrap())
            .is_ok());
    }

    struct NonTargetProbeMockAdapter {
        mode: &'static str,
    }

    impl WorkerAdapter for NonTargetProbeMockAdapter {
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
epoch_ms="${{REWIND_CLOCK_EPOCH_MS:-0}}"
delay_ms="${{REWIND_QUEUE_DELAY_MAX_MS:-0}}"
mode="{mode}"

cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"epoch=$epoch_ms delay=$delay_ms"}}
EOF

if [ "$mode" = "epoch_mid_harness_error" ]; then
  if [ "$epoch_ms" -le 100 ]; then
    echo '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}' > "$run_dir/.worker_result.json"
    exit 0
  elif [ "$epoch_ms" -ge 900 ]; then
    echo '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"bomb at '"$epoch_ms"'","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
  else
    echo '{{"status":"harness_error","exitCode":1,"steps":0,"virtualTimeNs":0,"failure":{{"kind":"agent_error","message":"agent attach failed","step":0,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
  fi
elif [ "$mode" = "epoch_target_not_reached_pass" ]; then
  if [ "$epoch_ms" -le 100 ]; then
    echo '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}' > "$run_dir/.worker_result.json"
    exit 0
  elif [ "$epoch_ms" -ge 900 ]; then
    echo '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"bomb at '"$epoch_ms"'","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
  else
    echo '{{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"targetReached":false,"failure":null}}' > "$run_dir/.worker_result.json"
    exit 0
  fi
elif [ "$mode" = "epoch_mid_different_signature" ]; then
  if [ "$epoch_ms" -le 100 ]; then
    echo '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}' > "$run_dir/.worker_result.json"
    exit 0
  elif [ "$epoch_ms" -ge 900 ]; then
    echo '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"AssertionError: bomb at '"$epoch_ms"'","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
  else
    echo '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"exception","message":"NullPointerException: unrelated at '"$epoch_ms"'","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
  fi
else
  if [ "$delay_ms" -le 100 ]; then
    echo '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}' > "$run_dir/.worker_result.json"
    exit 0
  elif [ "$delay_ms" -ge 900 ]; then
    echo '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"timeout at '"$delay_ms"'","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
  else
    echo '{{"status":"error","exitCode":1,"steps":1,"virtualTimeNs":0,"unmanagedThreadsObserved":1,"failure":{{"kind":"unmanaged_thread","message":"unmanaged","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
  fi
fi
"#,
                mode = self.mode
            );
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), script],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    #[test]
    fn bisect_time_does_not_overwrite_or_delete_failing_run_on_harness_error_or_target_not_reached() {
        // 1. Midpoint HarnessError retries once, then returns Inconclusive without deleting/overwriting first_fail_run_id.
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let cfg = BisectTimeConfig {
            from_epoch_ms: 0,
            to_epoch_ms: 1000,
            tolerance_ms: 1,
            probe_presets: false,
            presets: Vec::new(),
        };
        let report = execute_bisect_time(
            &store,
            &NonTargetProbeMockAdapter {
                mode: "epoch_mid_harness_error",
            },
            &base_req(),
            &cfg,
        )
        .unwrap();
        assert_eq!(report.verdict, BisectVerdict::Inconclusive);
        assert!(!report.transition_found);
        assert!(report.inconclusive_reason.is_some());
        assert_eq!(report.outcome_breakdown.target_pass, 1);
        assert_eq!(report.outcome_breakdown.target_failure, 1);
        assert_eq!(report.outcome_breakdown.harness_error, 2);
        let retained_id = report.first_fail_run_id.as_ref().expect("genuine failing run retained");
        let (retained_rec, _) = store.read_run_record(retained_id).unwrap();
        assert_eq!(classify_outcome(&retained_rec), OutcomeClass::TargetFailure);

        // 2. TargetNotReached with status=pass must NOT move passing bound (lo stays 0).
        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().to_path_buf());
        let report2 = execute_bisect_time(
            &store2,
            &NonTargetProbeMockAdapter {
                mode: "epoch_target_not_reached_pass",
            },
            &base_req(),
            &cfg,
        )
        .unwrap();
        assert_eq!(report2.verdict, BisectVerdict::Inconclusive);
        assert!(!report2.transition_found);
        assert_eq!(report2.last_pass_epoch_ms, Some(0));
        assert_eq!(report2.outcome_breakdown.target_not_reached, 2);
        let retained2 = store2
            .read_run_record(report2.first_fail_run_id.as_ref().unwrap())
            .unwrap()
            .0;
        assert_eq!(classify_outcome(&retained2), OutcomeClass::TargetFailure);

        // 3. Different failure signature at mid must NOT overwrite/delete genuine failing run.
        let dir3 = tempdir().unwrap();
        let store3 = RunStore::new(dir3.path().to_path_buf());
        let report3 = execute_bisect_time(
            &store3,
            &NonTargetProbeMockAdapter {
                mode: "epoch_mid_different_signature",
            },
            &base_req(),
            &cfg,
        )
        .unwrap();
        assert_eq!(report3.verdict, BisectVerdict::Inconclusive);
        assert!(!report3.transition_found);
        assert_eq!(report3.first_fail_epoch_ms, Some(1000));
        let retained3 = store3
            .read_run_record(report3.first_fail_run_id.as_ref().unwrap())
            .unwrap()
            .0;
        assert_eq!(classify_outcome(&retained3), OutcomeClass::TargetFailure);
    }

    #[test]
    fn queue_delay_bisect_preserves_genuine_failure_on_instrumentation_abort_and_retries_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let cfg = QueueDelayBisectConfig {
            min_delay_ms: 0,
            max_delay_ms: 1000,
            tolerance_ms: 1,
        };
        let report = execute_queue_delay_bisect(
            &store,
            &NonTargetProbeMockAdapter {
                mode: "delay_mid_instrumentation_abort",
            },
            &jvm_req(),
            &cfg,
        )
        .unwrap();
        assert!(!report.transition_found);
        assert_eq!(report.first_fail_delay_ms, Some(1000));
        assert_eq!(report.last_pass_delay_ms, Some(0));
        let retained = store
            .read_run_record(report.first_fail_run_id.as_ref().unwrap())
            .unwrap()
            .0;
        assert_eq!(classify_outcome(&retained), OutcomeClass::TargetFailure);

        // Verify transient invalid probe recovers when retry succeeds.
        struct TransientMidAdapter {
            mid_calls: AtomicUsize,
        }
        impl WorkerAdapter for TransientMidAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let delay = req.perturbations.queue_delay_max_ms.unwrap_or(0);
                let is_transient = delay > 0 && delay < 10 && self.mid_calls.fetch_add(1, Ordering::SeqCst) == 0;
                let script = if is_transient {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"error","exitCode":1,"steps":0,"virtualTimeNs":0,"failure":{"kind":"bind_exception","message":"Address already in use","step":0,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
exit 1
"#.to_string()
                } else {
                    format!(
                        r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}' > "$run_dir/events.jsonl"
if [ "{delay}" -ge 5 ]; then
  echo '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"delay fail","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
  exit 1
else
  echo '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}' > "$run_dir/.worker_result.json"
  exit 0
fi
"#
                    )
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().to_path_buf());
        let ok_report = execute_queue_delay_bisect(
            &store2,
            &TransientMidAdapter {
                mid_calls: AtomicUsize::new(0),
            },
            &jvm_req(),
            &QueueDelayBisectConfig {
                min_delay_ms: 0,
                max_delay_ms: 10,
                tolerance_ms: 1,
            },
        )
        .unwrap();
        assert!(ok_report.transition_found);
        assert_eq!(ok_report.first_fail_delay_ms, Some(5));
    }

    #[test]
    fn bisect_time_reverse_transition_inconclusive_retains_fail_run_and_reason() {
        // Reverse transition: from_epoch_ms fails, to_epoch_ms passes (`to_status == Pass`),
        // and midpoint ends with a different failure signature -> Inconclusive with reason.
        struct ReverseDiffSigAdapter;
        impl WorkerAdapter for ReverseDiffSigAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
epoch_ms="${REWIND_CLOCK_EPOCH_MS:-0}"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
if [ "$epoch_ms" -eq 0 ]; then
  echo '{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"expired cert before fix","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
  exit 1
elif [ "$epoch_ms" -eq 1000 ]; then
  echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
  exit 0
else
  echo '{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"null_pointer","message":"unexpected NPE","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
  exit 1
fi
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
        let store = RunStore::new(dir.path().to_path_buf());
        let cfg = BisectTimeConfig {
            from_epoch_ms: 0,
            to_epoch_ms: 1000,
            tolerance_ms: 1,
            probe_presets: false,
            presets: Vec::new(),
        };
        let report = execute_bisect_time(&store, &ReverseDiffSigAdapter, &base_req(), &cfg).unwrap();
        assert_eq!(report.verdict, BisectVerdict::Inconclusive);
        assert_eq!(report.from_status, RunStatus::Fail);
        assert_eq!(report.to_status, RunStatus::Pass);
        assert!(!report.transition_found);
        assert!(report
            .inconclusive_reason
            .as_deref()
            .is_some_and(|r| r.contains("different failure signature")));
        assert!(report.first_fail_run_id.is_some());
    }

    #[test]
    fn r07_queue_delay_bisect_sets_verdict_and_inconclusive_reason_for_all_outcomes() {
        struct QueueDelayOutcomeAdapter {
            mode: &'static str,
        }
        impl WorkerAdapter for QueueDelayOutcomeAdapter {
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
delay_ms="${{REWIND_QUEUE_DELAY_MAX_MS:-0}}"
mode="{mode}"
echo '{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}' > "$run_dir/events.jsonl"
case "$mode" in
  all_pass)
    echo '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}' > "$run_dir/.worker_result.json"
    exit 0
    ;;
  all_fail_same)
    echo '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"race boom","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    exit 1
    ;;
  all_fail_diff)
    if [ "$delay_ms" -eq 0 ]; then
      echo '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"error alpha","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    else
      echo '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"null_pointer","message":"error beta","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
    fi
    exit 1
    ;;
  endpoint_target_not_reached)
    if [ "$delay_ms" -eq 0 ]; then
      echo '{{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"targetReached":false,"failure":null}}' > "$run_dir/.worker_result.json"
    else
      echo '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}' > "$run_dir/.worker_result.json"
    fi
    exit 0
    ;;
  max_harness_error)
    if [ "$delay_ms" -eq 0 ]; then
      echo '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}' > "$run_dir/.worker_result.json"
      exit 0
    else
      echo '{{"status":"harness_error","exitCode":1,"steps":0,"virtualTimeNs":0,"failure":{{"kind":"agent_error","message":"broken agent","step":0,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
      exit 1
    fi
    ;;
esac
"#,
                    mode = self.mode
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let cfg = QueueDelayBisectConfig {
            min_delay_ms: 0,
            max_delay_ms: 100,
            tolerance_ms: 1,
        };

        let run_case = |mode: &'static str| -> QueueDelayBisectReport {
            let dir = tempdir().unwrap();
            let store = RunStore::new(dir.path().to_path_buf());
            execute_queue_delay_bisect(
                &store,
                &QueueDelayOutcomeAdapter { mode },
                &jvm_req(),
                &cfg,
            )
            .unwrap()
        };

        let all_pass = run_case("all_pass");
        assert_eq!(all_pass.verdict, BisectVerdict::AllPassed);
        assert!(all_pass.inconclusive_reason.is_none());

        let all_fail = run_case("all_fail_same");
        assert_eq!(all_fail.verdict, BisectVerdict::AllFailed);
        assert!(all_fail.inconclusive_reason.is_none());

        let diff_fail = run_case("all_fail_diff");
        assert_eq!(diff_fail.verdict, BisectVerdict::Inconclusive);
        assert!(diff_fail
            .inconclusive_reason
            .as_deref()
            .is_some_and(|r| r.contains("different failure signatures")));

        let tnr = run_case("endpoint_target_not_reached");
        assert_eq!(tnr.verdict, BisectVerdict::Inconclusive);
        assert!(tnr
            .inconclusive_reason
            .as_deref()
            .is_some_and(|r| r.contains("target_not_reached")));

        let herr = run_case("max_harness_error");
        assert_eq!(herr.verdict, BisectVerdict::Inconclusive);
        assert!(herr
            .inconclusive_reason
            .as_deref()
            .is_some_and(|r| r.contains("harness_error")));
    }

    #[test]
    fn parse_epoch_millis_and_bisect_time_handle_i64_min_and_wide_spans_without_overflow() {
        assert_eq!(
            parse_epoch_millis(&i64::MIN.to_string()).unwrap(),
            i64::MIN
        );
        assert_eq!(
            parse_epoch_millis(&format!("{}ms", i64::MIN)).unwrap(),
            i64::MIN
        );

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let cfg = BisectTimeConfig {
            from_epoch_ms: i64::MIN,
            to_epoch_ms: i64::MAX,
            tolerance_ms: 1,
            probe_presets: false,
            presets: Vec::new(),
        };
        let report = execute_bisect_time(
            &store,
            &TimeBombMockAdapter { bomb_epoch_ms: 0 },
            &base_req(),
            &cfg,
        )
        .unwrap();
        assert_eq!(report.verdict, BisectVerdict::TransitionFound);
        assert!(report.transition_found);
        assert_eq!(report.last_pass_epoch_ms, Some(-1));
        assert_eq!(report.first_fail_epoch_ms, Some(0));
    }

    #[test]
    fn bisect_time_failing_or_invalid_requested_presets_prevent_all_passed() {
        // 1. Range [2024-01-01, 2024-01-02] passes, but LeapDay preset (2024-02-29) fails.
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let cfg = BisectTimeConfig {
            from_epoch_ms: parse_epoch_millis("2024-01-01").unwrap(),
            to_epoch_ms: parse_epoch_millis("2024-01-02").unwrap(),
            tolerance_ms: 1000,
            probe_presets: true,
            presets: vec![ClockEpoch::LeapDay],
        };
        let report = execute_bisect_time(
            &store,
            &TimeBombMockAdapter {
                bomb_epoch_ms: parse_epoch_millis("2024-02-29").unwrap(),
            },
            &base_req(),
            &cfg,
        )
        .unwrap();
        assert_ne!(report.verdict, BisectVerdict::AllPassed);
        assert_eq!(report.verdict, BisectVerdict::Inconclusive);
        assert!(report.first_fail_run_id.is_some());
        assert!(report
            .inconclusive_reason
            .as_deref()
            .is_some_and(|r| r.contains("leap_day")));

        // 2. Single-point range passes, but preset fails with HarnessError -> Inconclusive.
        struct PresetHarnessErrorAdapter;
        impl WorkerAdapter for PresetHarnessErrorAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let is_preset = req.perturbations.clock_epoch.is_some();
                let script = if is_preset {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"harness_error","exitCode":1,"steps":0,"virtualTimeNs":0,"failure":{"kind":"agent","message":"broken preset","step":0,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
exit 1
"#
                } else {
                    r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
exit 0
"#
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }
        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().to_path_buf());
        let same_day = parse_epoch_millis("2024-01-01").unwrap();
        let cfg2 = BisectTimeConfig {
            from_epoch_ms: same_day,
            to_epoch_ms: same_day,
            tolerance_ms: 1000,
            probe_presets: true,
            presets: vec![ClockEpoch::Y2038],
        };
        let report2 =
            execute_bisect_time(&store2, &PresetHarnessErrorAdapter, &base_req(), &cfg2)
                .unwrap();
        assert_ne!(report2.verdict, BisectVerdict::AllPassed);
        assert_eq!(report2.verdict, BisectVerdict::Inconclusive);
        assert!(report2
            .inconclusive_reason
            .as_deref()
            .is_some_and(|r| r.contains("y2038") && r.contains("harness_error")));
    }

    #[test]
    fn bisect_time_and_queue_delay_require_exact_line_match_in_failure_signature() {
        struct LineShiftAdapter;
        impl WorkerAdapter for LineShiftAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
epoch_ms="${REWIND_CLOCK_EPOCH_MS:-}"
delay_ms="${REWIND_QUEUE_DELAY_MAX_MS:-}"
val="${epoch_ms:-$delay_ms}"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
if [ "$val" = "0" ]; then
  echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
  exit 0
elif [ "$val" = "100" ]; then
  echo '{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"AssertionError: failed","step":1,"thread":"T0","location":{"file":"app.py","line":20,"function":"test_bug"},"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
  exit 1
else
  echo '{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"AssertionError: failed","step":1,"thread":"T0","location":{"file":"app.py","line":99,"function":"test_bug"},"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
  exit 1
fi
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec!["-c".to_string(), script.to_string()],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir1 = tempdir().unwrap();
        let store1 = RunStore::new(dir1.path().to_path_buf());
        let time_report = execute_bisect_time(
            &store1,
            &LineShiftAdapter,
            &base_req(),
            &BisectTimeConfig {
                from_epoch_ms: 0,
                to_epoch_ms: 100,
                tolerance_ms: 1,
                probe_presets: false,
                presets: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(time_report.verdict, BisectVerdict::Inconclusive);
        assert!(
            time_report
                .inconclusive_reason
                .as_deref()
                .is_some_and(|r| r.contains("different failure signature")),
            "{time_report:?}"
        );

        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().to_path_buf());
        let delay_report = execute_queue_delay_bisect(
            &store2,
            &LineShiftAdapter,
            &jvm_req(),
            &QueueDelayBisectConfig {
                min_delay_ms: 0,
                max_delay_ms: 100,
                tolerance_ms: 1,
            },
        )
        .unwrap();
        assert_eq!(delay_report.verdict, BisectVerdict::Inconclusive);
        assert!(
            delay_report
                .inconclusive_reason
                .as_deref()
                .is_some_and(|r| r.contains("different failure signature")),
            "{delay_report:?}"
        );
    }

    #[test]
    fn bisect_time_persists_explicit_numeric_clock_epoch_ms_without_contaminating_presets() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let cfg = BisectTimeConfig {
            from_epoch_ms: 1_740_000_000_000,
            to_epoch_ms: 1_760_000_000_000,
            tolerance_ms: 86_400_000,
            probe_presets: true,
            presets: vec![ClockEpoch::Y2038],
        };
        let report = execute_bisect_time(
            &store,
            &TimeBombMockAdapter {
                bomb_epoch_ms: 1_750_000_000_000,
            },
            &base_req(),
            &cfg,
        )
        .unwrap();
        assert_eq!(report.verdict, BisectVerdict::TransitionFound);
        let fail_id = report.first_fail_run_id.as_deref().unwrap();
        let (fail_rec, _) = store.read_run_record(fail_id).unwrap();
        assert_eq!(fail_rec.perturbations.clock_epoch, None);
        assert_eq!(
            fail_rec.perturbations.clock_epoch_ms,
            report.first_fail_epoch_ms
        );

        let preset = report.preset_results.first().unwrap();
        let (preset_rec, _) = store.read_run_record(&preset.run_id).unwrap();
        assert_eq!(preset_rec.perturbations.clock_epoch, Some(ClockEpoch::Y2038));
        assert_eq!(preset_rec.perturbations.clock_epoch_ms, None);
    }

    #[test]
    fn queue_delay_bisect_rejects_python_runtime_before_launching_probes() {
        struct PanicAdapter;
        impl WorkerAdapter for PanicAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                panic!("adapter must not be invoked when runtime does not support queue-delay");
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let py_req = base_req();
        assert_eq!(py_req.runtime, RuntimeKind::Python);
        let cfg = QueueDelayBisectConfig {
            min_delay_ms: 0,
            max_delay_ms: 100,
            tolerance_ms: 1,
        };
        let err = execute_queue_delay_bisect(&store, &PanicAdapter, &py_req, &cfg)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("JVM runtime") && err.contains("python"),
            "unexpected error: {err}"
        );
        assert!(store.list_runs(None, None, 0).unwrap().is_empty());
    }

    #[test]
    fn bisect_time_defers_passing_probe_cleanup_and_marks_pruned_presets() {
        use std::sync::Mutex;

        struct RecordingTimeAdapter {
            store_root: std::path::PathBuf,
            dirs_seen_per_probe: Mutex<Vec<Vec<String>>>,
        }

        impl WorkerAdapter for RecordingTimeAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                _run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let mut current_dirs: Vec<String> = std::fs::read_dir(&self.store_root)
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                current_dirs.sort();
                self.dirs_seen_per_probe.lock().unwrap().push(current_dirs);

                let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
epoch_ms="${REWIND_CLOCK_EPOCH_MS:-0}"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
if [ "$epoch_ms" -ge 1800000000000 ] && [ "$epoch_ms" -lt 2000000000000 ]; then
  echo '{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"window fail","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
  exit 1
fi
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
exit 0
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
        let store = RunStore::new(dir.path().to_path_buf());
        let adapter = RecordingTimeAdapter {
            store_root: dir.path().to_path_buf(),
            dirs_seen_per_probe: Mutex::new(Vec::new()),
        };
        let cfg = BisectTimeConfig {
            from_epoch_ms: 1_750_000_000_000,
            to_epoch_ms: 1_850_000_000_000,
            tolerance_ms: 10_000_000_000,
            probe_presets: true,
            presets: vec![ClockEpoch::LeapDay, ClockEpoch::Y2038],
        };
        let report = execute_bisect_time(&store, &adapter, &base_req(), &cfg).unwrap();
        assert_eq!(report.verdict, BisectVerdict::TransitionFound);

        // No probe deletion happened mid-operation: directories only grew monotonically.
        let snapshots = adapter.dirs_seen_per_probe.lock().unwrap().clone();
        assert!(snapshots.len() >= 4);
        for pair in snapshots.windows(2) {
            let prev: HashSet<&String> = pair[0].iter().collect();
            let curr: HashSet<&String> = pair[1].iter().collect();
            assert!(
                prev.is_subset(&curr) && curr.len() == prev.len() + 1,
                "mid-operation run deleted prematurely: prev={prev:?} curr={curr:?}"
            );
        }

        // Passing presets were deleted post-operation and explicitly marked pruned with cleared run_id.
        assert_eq!(report.preset_results.len(), 2);
        for preset in &report.preset_results {
            assert!(preset.passed);
            assert!(preset.pruned, "passing preset should be marked pruned");
            assert!(preset.run_id.is_empty(), "pruned preset must clear run_id");
        }

        // Only the final failing run remains retained on disk.
        let retained = store.list_runs(None, None, 0).unwrap();
        assert_eq!(retained.len(), 1);
        assert_eq!(Some(&retained[0].run_id), report.first_fail_run_id.as_ref());
    }

    #[cfg(unix)]
    #[test]
    fn dst_epoch_preset_and_dst_timezone_cross_real_utc_offset_transition() {
        use crate::prng::perturbation_caps::{effective_timezone, DST_TIMEZONE};
        use crate::schema::PerturbationConfig;

        let epoch_ms = clock_epoch_preset_ms(ClockEpoch::Dst);
        let p = PerturbationConfig {
            clock_epoch: Some(ClockEpoch::Dst),
            ..Default::default()
        };
        let tz = effective_timezone(RuntimeKind::Jvm, 0, "", &p);
        assert_eq!(tz, "America/New_York");
        assert_eq!(tz, DST_TIMEZONE);

        let py = std::env::var_os("REWIND_TEST_PYTHON")
            .unwrap_or_else(|| std::ffi::OsString::from("python3"));
        let out = std::process::Command::new(py)
            .env("TZ", &tz)
            .args([
                "-c",
                "import sys, time; \
                 t0 = int(sys.argv[1]) // 1000; \
                 t1 = (int(sys.argv[1]) + 1000) // 1000; \
                 a = time.localtime(t0); \
                 b = time.localtime(t1); \
                 print(f'{a.tm_gmtoff},{a.tm_isdst},{b.tm_gmtoff},{b.tm_isdst}')",
                &epoch_ms.to_string(),
            ])
            .output()
            .expect("python3 must run to check DST transition");
        assert!(
            out.status.success(),
            "python DST check failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let nums: Vec<i64> = stdout
            .trim()
            .split(',')
            .map(|s| s.parse::<i64>().unwrap())
            .collect();
        // Before 2025-11-02T06:00:00Z: EDT (-14400s, isdst=1); after: EST (-18000s, isdst=0).
        assert_eq!(nums, vec![-14400, 1, -18000, 0], "TZ={tz} epoch_ms={epoch_ms}");
    }
}
