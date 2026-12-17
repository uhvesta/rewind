//! Sleep-site discovery and sleep scaling sweep: fork-based `0x`, `2x`, `never`, and
//! full-run `starve` (sleep as synchronization).

use crate::runner::{execute_single_run, RunMode, RunRequest, WorkerAdapter, WorkerCommand};
use crate::schema::{
    classify_outcome, tag_perturbation_and_signature, CanonicalEvent, EventKind, ExpectedSignature,
    OutcomeBreakdown, OutcomeClass, RunRecord, RunStatus, RuntimeKind, StrategyKind,
};
use crate::store::RunStore;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

/// `WorkerAdapter` wrapper that injects/overrides environment variables and disables
/// persistent warm-worker reuse so fresh worker processes pick up the overrides.
pub struct EnvOverlayAdapter<'a> {
    pub inner: &'a dyn WorkerAdapter,
    pub env_overrides: Vec<(String, String)>,
}

impl WorkerAdapter for EnvOverlayAdapter<'_> {
    fn build_command(
        &self,
        req: &RunRequest,
        run_dir: &Path,
        config_path: &Path,
    ) -> Result<WorkerCommand> {
        let mut cmd = self.inner.build_command(req, run_dir, config_path)?;
        if !self.env_overrides.is_empty() {
            cmd.env
                .retain(|(k, _)| !self.env_overrides.iter().any(|(ok, _)| ok == k));
            cmd.env.extend(self.env_overrides.iter().cloned());
        }
        Ok(cmd)
    }

    fn build_server_command(&self, _req: &RunRequest) -> Result<Option<WorkerCommand>> {
        Ok(None)
    }

    fn launch_fingerprint(&self, req: &RunRequest) -> String {
        let overlay = crate::runner::worker_command_fingerprint(
            &WorkerCommand {
                program: String::new(),
                args: Vec::new(),
                env: self.env_overrides.clone(),
                cwd: None,
            },
            &[],
        );
        format!("{}+overlay:{overlay}", self.inner.launch_fingerprint(req))
    }
}

/// A unique sleep or timed-wait site discovered in a canonical event trace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SleepSite {
    pub step: u64,
    pub loc: String,
    pub op: String,
    pub tid: String,
    pub delta_ns: Option<u64>,
    pub detail: String,
}

/// Perturbation mode applied to a discovered sleep site.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepScaleMode {
    #[serde(rename = "0x", alias = "zero_x")]
    ZeroX,
    #[serde(rename = "2x", alias = "two_x")]
    TwoX,
    Never,
    /// JVM only: the first sleep at the site that runs while another thread is runnable gives that
    /// thread no progress (the clock advances by the sleep, the sleeper keeps running). A failure is
    /// marked `timing_margin` with the sleep duration as the margin. Probed as full runs, not forks.
    Starve,
}

impl SleepScaleMode {
    /// Wire value passed via `REWIND_SLEEP_SCALE` and recorded as `perturbations.sleepScaleFactor`.
    pub fn as_str(self) -> &'static str {
        match self {
            SleepScaleMode::ZeroX => "0x",
            SleepScaleMode::TwoX => "2x",
            SleepScaleMode::Never => "never",
            SleepScaleMode::Starve => "starve",
        }
    }
}

/// Seeds tried by the `starve` probe of each sleep site: full runs from the start, because the
/// baseline's schedule may already have run the other thread to completion before the sleep.
pub const STARVE_PROBE_SEEDS: u64 = 4;

impl fmt::Display for SleepScaleMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Result of forking from a single `(SleepSite, SleepScaleMode)` probe.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SleepSweepProbeResult {
    pub site: SleepSite,
    pub mode: SleepScaleMode,
    pub fork_from_step: u64,
    pub run_id: String,
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_class: Option<OutcomeClass>,
    pub flipped: bool,
    pub failure_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perturbation_induced: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perturbation_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_matched: Option<bool>,
    /// `starve` probes: the seed of the reported full run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    /// `starve` probes: the starved sleep's duration when the run failed with the `timing_margin`
    /// marking (the margin the test relied on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_margin_ns: Option<u64>,
}

/// Summary report returned by [`execute_sleep_sweep`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SleepSweepReport {
    pub baseline_run_id: String,
    pub baseline_status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_outcome: Option<OutcomeClass>,
    pub discovered_sites: Vec<SleepSite>,
    pub probes: Vec<SleepSweepProbeResult>,
    pub flipping_sites: Vec<SleepSite>,
    pub retained_run_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub perturbation_induced_flips: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub original_race_flips: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub signature_matched_runs: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub unmatched_failures: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub invalid_probes: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub inconclusive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inconclusive_reason: Option<String>,
    #[serde(default)]
    pub outcome_breakdown: OutcomeBreakdown,
}

fn extract_delta_ns(detail: &str) -> Option<u64> {
    for key in ["delta_ns=", "duration_ns="] {
        if let Some(idx) = detail.find(key) {
            let rest = &detail[idx + key.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                if let Ok(val) = digits.parse::<u64>() {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn is_sleep_or_timed_event(ev: &CanonicalEvent) -> bool {
    if matches!(ev.kind, EventKind::Sleep | EventKind::Timeout) {
        return true;
    }
    let op_lower = ev.op.to_ascii_lowercase();
    op_lower.contains("sleep") || op_lower.contains("timed")
}

fn is_unconditional_sleep(site: &SleepSite) -> bool {
    let op = site.op.to_ascii_lowercase();
    (op == "sleep"
        || op.ends_with(".sleep")
        || op == "time.sleep"
        || op == "asyncio.sleep"
        || op == "thread.sleep")
        && !op.contains("wait")
        && !op.contains("timed")
        && !op.contains("timeout")
}

/// Extract unique sleep/timed-wait sites (by `loc`) in trace order.
pub fn discover_sleep_sites(events: &[CanonicalEvent]) -> Vec<SleepSite> {
    let mut seen_locs = BTreeSet::new();
    let mut sites = Vec::new();
    for ev in events {
        if !is_sleep_or_timed_event(ev) {
            continue;
        }
        if !seen_locs.insert(ev.loc.clone()) {
            continue;
        }
        sites.push(SleepSite {
            step: ev.step,
            loc: ev.loc.clone(),
            op: ev.op.clone(),
            tid: ev.tid.clone(),
            // The JVM agent puts `delta_ns=` in `res`, the Python runtime in `detail`.
            delta_ns: extract_delta_ns(&ev.detail).or_else(|| extract_delta_ns(&ev.res)),
            detail: ev.detail.clone(),
        });
    }
    sites
}

fn extract_margin_ns(detail: &str) -> Option<u64> {
    let idx = detail.find("margin_ns=")?;
    let digits: String = detail[idx + "margin_ns=".len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// The margin of a run that failed after a starved sleep: the agent's `diag.timing_margin` event
/// with `sleep_starved=true` (emitted only for failing runs), else `None`.
pub fn starved_sleep_margin_ns(events: &[CanonicalEvent]) -> Option<u64> {
    events
        .iter()
        .find(|ev| ev.op == "diag.timing_margin" && ev.detail.contains("sleep_starved=true"))
        .map(|ev| extract_margin_ns(&ev.detail).unwrap_or(0))
}

/// Run a seed-0 baseline, discover sleep sites, fork each site under `0x`, `2x`, and `never`
/// sleep scaling, and (JVM, plain sleeps) probe `starve` as full runs over
/// [`STARVE_PROBE_SEEDS`] seeds, to detect timing-dependent races and timeouts.
pub fn execute_sleep_sweep(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
) -> Result<SleepSweepReport> {
    execute_sleep_sweep_with_signature(store, adapter, template_req, None)
}

/// Run a sleep sweep while evaluating each probe against an optional [`ExpectedSignature`] and
/// distinguishing synthetic perturbation flips from original-race flips.
pub fn execute_sleep_sweep_with_signature(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    expected_signature: Option<&ExpectedSignature>,
) -> Result<SleepSweepReport> {
    let mut baseline_req = template_req.clone();
    baseline_req.mode = RunMode::Check;
    baseline_req.seed = 0;
    baseline_req.pass_fast = false;
    baseline_req.no_cache = true;

    let baseline_rec = execute_single_run(store, adapter, &baseline_req)?;
    let baseline_class = classify_outcome(&baseline_rec);
    let mut outcome_breakdown = OutcomeBreakdown::default();
    outcome_breakdown.add_outcome(baseline_class);
    let retained_run_ids = vec![baseline_rec.run_id.clone()];

    if !baseline_class.is_valid_run() {
        return Ok(SleepSweepReport {
            baseline_run_id: baseline_rec.run_id,
            baseline_status: baseline_rec.status,
            baseline_outcome: Some(baseline_class),
            discovered_sites: Vec::new(),
            probes: Vec::new(),
            flipping_sites: Vec::new(),
            retained_run_ids,
            perturbation_induced_flips: 0,
            original_race_flips: 0,
            signature_matched_runs: 0,
            unmatched_failures: 0,
            invalid_probes: 0,
            inconclusive: true,
            inconclusive_reason: Some(format!(
                "baseline probe ended with {} instead of a valid target outcome",
                baseline_class
            )),
            outcome_breakdown,
        });
    }

    let baseline_dir = store.root().join(&baseline_rec.run_id);
    let events = if baseline_dir.join("events.jsonl").is_file() {
        store.read_run_events(&baseline_dir)?.0
    } else {
        Vec::new()
    };

    let discovered_sites = discover_sleep_sites(&events);
    let mut probes = Vec::new();
    let mut flipping_sites = Vec::new();
    let mut flipping_locs = BTreeSet::new();
    let mut retained_run_ids = retained_run_ids;
    let mut perturbation_induced_flips = 0usize;
    let mut original_race_flips = 0usize;
    let mut signature_matched_runs = 0usize;
    let mut unmatched_failures = 0usize;
    let mut invalid_probes = 0usize;
    let mut first_invalid_reason: Option<String> = None;

    let modes = [
        SleepScaleMode::ZeroX,
        SleepScaleMode::TwoX,
        SleepScaleMode::Never,
    ];

    for site in &discovered_sites {
        let fork_from_step = site.step.saturating_sub(1);
        for mode in modes {
            let mut fork_req = template_req.clone();
            fork_req.mode = RunMode::Fork {
                parent_run_id: baseline_rec.run_id.clone(),
                parent_dir: baseline_dir.clone(),
                from_step: fork_from_step,
            };
            fork_req.pass_fast = false;
            fork_req.no_cache = true;
            match mode {
                SleepScaleMode::ZeroX => {
                    fork_req.strategy = StrategyKind::Wakeup;
                }
                SleepScaleMode::TwoX => {
                    fork_req.strategy = StrategyKind::Starve;
                }
                SleepScaleMode::Never => {
                    fork_req.strategy = StrategyKind::Starve;
                    fork_req.seed = template_req.seed.wrapping_add(1);
                    fork_req.perturbations.timeout_chaos = true;
                }
                SleepScaleMode::Starve => unreachable!("starve probes are full runs"),
            }
            // Recorded in run.json (and exported to the worker from there), so `rewind replay` of a
            // probe re-applies the scaling instead of replaying it unscaled (F-PREEMPT-80).
            fork_req.perturbations.sleep_scale_factor = Some(mode.as_str().to_string());
            fork_req.perturbations.sleep_scale_site = Some(site.loc.clone());

            let overlay = EnvOverlayAdapter {
                inner: adapter,
                env_overrides: vec![
                    (
                        "REWIND_SLEEP_SCALE".to_string(),
                        mode.as_str().to_string(),
                    ),
                    ("REWIND_SLEEP_SITE".to_string(), site.loc.clone()),
                ],
            };

            let mut probe_rec = execute_single_run(store, &overlay, &fork_req)?;
            tag_perturbation_and_signature(
                &mut probe_rec,
                expected_signature,
                Some(&format!("sleep_sweep:{}", mode.as_str())),
            );
            let probe_class = classify_outcome(&probe_rec);
            outcome_breakdown.add_outcome(probe_class);
            if !probe_class.is_valid_run() {
                invalid_probes += 1;
                if first_invalid_reason.is_none() {
                    first_invalid_reason = Some(format!(
                        "probe [{}] @ {} ended with {} instead of a valid target outcome",
                        mode, site.loc, probe_class
                    ));
                }
            }
            let raw_flipped = baseline_class.is_valid_run()
                && probe_class.is_valid_run()
                && probe_class != baseline_class;
            // Making an unconditional sleep (`time.sleep` / `Thread.sleep`) never return always
            // causes a synthetic timeout/deadlock even when there is no race; do not report that
            // as a real flipping site unless a 0x/2x or non-perturbation probe also flipped.
            let unconditional_never_fp = mode == SleepScaleMode::Never
                && is_unconditional_sleep(site)
                && probe_rec.perturbation_induced == Some(true);
            let flipped = raw_flipped && !unconditional_never_fp;
            let failure_message = probe_rec.failure.as_ref().map(|f| f.message.clone());

            if flipped {
                if probe_rec.perturbation_induced == Some(true) {
                    perturbation_induced_flips += 1;
                } else {
                    original_race_flips += 1;
                }
            }
            if probe_class == OutcomeClass::TargetFailure && probe_rec.signature_matched == Some(true)
            {
                signature_matched_runs += 1;
            } else if probe_class == OutcomeClass::TargetFailure
                && probe_rec.signature_matched == Some(false)
            {
                unmatched_failures += 1;
            }

            if flipped || probe_class != OutcomeClass::TargetPass {
                store.write_run_record(&store.root().join(&probe_rec.run_id), &probe_rec)?;
                retained_run_ids.push(probe_rec.run_id.clone());
            } else {
                let _ = store.delete_run(&probe_rec.run_id);
            }

            if flipped && flipping_locs.insert(site.loc.clone()) {
                flipping_sites.push(site.clone());
            }

            probes.push(SleepSweepProbeResult {
                site: site.clone(),
                mode,
                fork_from_step,
                run_id: probe_rec.run_id,
                status: probe_rec.status,
                outcome_class: Some(probe_class),
                flipped,
                failure_message,
                perturbation_induced: probe_rec.perturbation_induced,
                perturbation_kind: probe_rec.perturbation_kind,
                signature_matched: probe_rec.signature_matched,
                seed: None,
                timing_margin_ns: None,
            });
        }

        // `starve`: full runs from the start (the fork point above lies after the other thread may
        // already have finished), over a few seeds so some schedule reaches the sleep first.
        // Only the JVM agent implements it, and only for plain sleeps.
        if template_req.runtime != RuntimeKind::Jvm
            || !is_unconditional_sleep(site)
            || baseline_class != OutcomeClass::TargetPass
        {
            continue;
        }
        let mode = SleepScaleMode::Starve;
        let mut reported: Option<(u64, RunRecord, OutcomeClass, Option<u64>)> = None;
        for seed in 0..STARVE_PROBE_SEEDS {
            let mut req = template_req.clone();
            req.mode = RunMode::Check;
            req.seed = seed;
            req.pass_fast = false;
            req.no_cache = true;
            req.perturbations.sleep_scale_factor = Some(mode.as_str().to_string());
            req.perturbations.sleep_scale_site = Some(site.loc.clone());
            let overlay = EnvOverlayAdapter {
                inner: adapter,
                env_overrides: vec![
                    ("REWIND_SLEEP_SCALE".to_string(), mode.as_str().to_string()),
                    ("REWIND_SLEEP_SITE".to_string(), site.loc.clone()),
                ],
            };
            let mut rec = execute_single_run(store, &overlay, &req)?;
            tag_perturbation_and_signature(
                &mut rec,
                expected_signature,
                Some(&format!("sleep_sweep:{}", mode.as_str())),
            );
            let rec_class = classify_outcome(&rec);
            outcome_breakdown.add_outcome(rec_class);
            if !rec_class.is_valid_run() {
                invalid_probes += 1;
                if first_invalid_reason.is_none() {
                    first_invalid_reason = Some(format!(
                        "probe [{}] @ {} (seed={}) ended with {} instead of a valid target outcome",
                        mode, site.loc, seed, rec_class
                    ));
                }
            }
            let margin = if rec_class == OutcomeClass::TargetFailure {
                let dir = store.root().join(&rec.run_id);
                if dir.join("events.jsonl").is_file() {
                    starved_sleep_margin_ns(&store.read_run_events(&dir)?.0)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((_, prev, prev_class, _)) = reported.take() {
                if prev_class == OutcomeClass::TargetPass {
                    let _ = store.delete_run(&prev.run_id);
                } else {
                    store.write_run_record(&store.root().join(&prev.run_id), &prev)?;
                    retained_run_ids.push(prev.run_id);
                }
            }
            let done = margin.is_some();
            reported = Some((seed, rec, rec_class, margin));
            if done {
                break;
            }
        }
        let Some((seed, rec, rec_class, margin)) = reported else {
            continue;
        };
        // Only a valid target failure that followed a starved sleep is this site's flip; any other
        // non-pass outcome is retained and reported separately without counting as a flip.
        let flipped = rec_class == OutcomeClass::TargetFailure && margin.is_some();
        if flipped {
            if rec.perturbation_induced == Some(true) {
                perturbation_induced_flips += 1;
            } else {
                original_race_flips += 1;
            }
        }
        if rec_class == OutcomeClass::TargetFailure && rec.signature_matched == Some(true) {
            signature_matched_runs += 1;
        } else if rec_class == OutcomeClass::TargetFailure && rec.signature_matched == Some(false) {
            unmatched_failures += 1;
        }
        if rec_class != OutcomeClass::TargetPass {
            store.write_run_record(&store.root().join(&rec.run_id), &rec)?;
            retained_run_ids.push(rec.run_id.clone());
        } else {
            let _ = store.delete_run(&rec.run_id);
        }
        if flipped && flipping_locs.insert(site.loc.clone()) {
            flipping_sites.push(site.clone());
        }
        probes.push(SleepSweepProbeResult {
            site: site.clone(),
            mode,
            fork_from_step: 0,
            run_id: rec.run_id,
            status: rec.status,
            outcome_class: Some(rec_class),
            flipped,
            failure_message: rec.failure.as_ref().map(|f| f.message.clone()),
            perturbation_induced: rec.perturbation_induced,
            perturbation_kind: rec.perturbation_kind,
            signature_matched: rec.signature_matched,
            seed: Some(seed),
            timing_margin_ns: margin,
        });
    }

    let inconclusive = invalid_probes > 0 || outcome_breakdown.invalid_runs() > 0;
    let inconclusive_reason = if inconclusive {
        first_invalid_reason
    } else {
        None
    };

    Ok(SleepSweepReport {
        baseline_run_id: baseline_rec.run_id,
        baseline_status: baseline_rec.status,
        baseline_outcome: Some(baseline_class),
        discovered_sites,
        probes,
        flipping_sites,
        retained_run_ids,
        perturbation_induced_flips,
        original_race_flips,
        signature_matched_runs,
        unmatched_failures,
        invalid_probes,
        inconclusive,
        inconclusive_reason,
        outcome_breakdown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{
        PerturbationConfig, RuntimeKind, DEFAULT_LOCALE, DEFAULT_TIMEZONE, DEFAULT_VIRTUAL_CPUS,
    };
    use tempfile::tempdir;

    struct DummyServerAdapter;

    impl WorkerAdapter for DummyServerAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "exit 0".to_string()],
                env: vec![
                    ("EXISTING".to_string(), "old".to_string()),
                    ("KEEP".to_string(), "yes".to_string()),
                ],
                cwd: None,
            })
        }

        fn build_server_command(&self, _req: &RunRequest) -> Result<Option<WorkerCommand>> {
            Ok(Some(WorkerCommand {
                program: "server".to_string(),
                args: Vec::new(),
                env: Vec::new(),
                cwd: None,
            }))
        }
    }

    struct SleepMockAdapter;

    impl WorkerAdapter for SleepMockAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
strategy=$(sed -n 's/.*"strategy": *"\([^"]*\)".*/\1/p' "$cfg")
timeout_chaos=$(sed -n 's/.*"timeoutChaos": *\([a-z]*\).*/\1/p' "$cfg")

cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line","loc":"WorkerTest.java:10","res":"","detail":"setup"}
{"step":2,"t":100,"tid":"T0","kind":"SLEEP","op":"Thread.sleep","loc":"WorkerTest.java:20","res":"","detail":"delta_ns=5000000"}
{"step":3,"t":5000100,"tid":"T0","kind":"STEP","op":"timedWait","loc":"WorkerTest.java:35","res":"","detail":"delta_ns=1000"}
EOF

if [ "$mode" = "fork" ] && [ "$REWIND_SLEEP_SITE" = "WorkerTest.java:20" ] && [ "$REWIND_SLEEP_SCALE" = "0x" ] && [ "$strategy" = "wakeup" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":3,"virtualTimeNs":100,"failure":{"kind":"assertion","message":"race exposed at 0x sleep","step":3,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi

if [ "$mode" = "fork" ] && [ "$REWIND_SLEEP_SITE" = "WorkerTest.java:35" ] && [ "$REWIND_SLEEP_SCALE" = "never" ] && [ "$timeout_chaos" = "true" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"timeout","exitCode":1,"steps":3,"virtualTimeNs":999,"failure":{"kind":"timeout","message":"never woke up","step":3,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi

cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":3,"virtualTimeNs":5000100,"failure":null}
EOF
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

    /// Baseline passes with the worker already finished before the sleep (no fork can flip it);
    /// full `starve` runs fail on seed 1 for an unrelated reason and on seed 2 after a starved sleep.
    struct StarveMockAdapter;

    impl WorkerAdapter for StarveMockAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let script = r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
seed=$(sed -n 's/.*"seed": *\([0-9]*\).*/\1/p' "$cfg")

cat > "$run_dir/events.jsonl" <<EOF
{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}
{"step":1,"t":0,"tid":"T1","kind":"STEP","op":"line","loc":"SleepSync.java:9","res":"","detail":"worker"}
{"step":2,"t":0,"tid":"T0","kind":"SLEEP","op":"sleep","loc":"SleepSync.java:20","res":"delta_ns=50000000","detail":"jitter_ns=0"}
EOF

if [ "$mode" = "run" ] && [ "$REWIND_SLEEP_SCALE" = "starve" ] && [ "$seed" = "1" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":2,"virtualTimeNs":0,"failure":{"kind":"exception","message":"unrelated","step":2,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi

if [ "$mode" = "run" ] && [ "$REWIND_SLEEP_SCALE" = "starve" ] && [ "$REWIND_SLEEP_SITE" = "SleepSync.java:20" ] && [ "$seed" = "2" ]; then
  cat >> "$run_dir/events.jsonl" <<EOF
{"step":3,"t":50000000,"tid":"T0","kind":"STEP","op":"diag.timing_margin","loc":"SleepSync.java:20","res":"timing_margin","detail":"timing_margin sleep_starved=true margin_ns=50000000 sleep_site=SleepSync.java:20 vtime_ns=50000000"}
EOF
  cat > "$run_dir/.worker_result.json" <<EOF
{"status":"fail","exitCode":1,"steps":3,"virtualTimeNs":50000000,"failure":{"kind":"assertion","message":"expected 42 but was 0","step":3,"thread":"T0","location":null,"deadlock":null,"divergence":null}}
EOF
  exit 1
fi

cat > "$run_dir/.worker_result.json" <<EOF
{"status":"pass","exitCode":0,"steps":2,"virtualTimeNs":50000000,"failure":null}
EOF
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

    fn base_req(target: &str) -> RunRequest {
        RunRequest {
            runtime: RuntimeKind::Jvm,
            target: target.to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 7,
            depth: 3,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:test".to_string(),
            runtime_version: "21".to_string(),
            unmanaged_block_ms: 2000,
            target_kind: "junit".to_string(),
            preempt_on: "sync".to_string(),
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
            pass_fast: true,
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
    fn env_overlay_overrides_env_and_disables_server() {
        let req = base_req("com.example.Test");
        let inner = DummyServerAdapter;
        let overlay = EnvOverlayAdapter {
            inner: &inner,
            env_overrides: vec![
                ("EXISTING".to_string(), "new".to_string()),
                ("ADDED".to_string(), "val".to_string()),
            ],
        };

        let cmd = overlay
            .build_command(&req, Path::new("/tmp"), Path::new("/tmp/cfg.json"))
            .unwrap();
        assert_eq!(
            cmd.env,
            vec![
                ("KEEP".to_string(), "yes".to_string()),
                ("EXISTING".to_string(), "new".to_string()),
                ("ADDED".to_string(), "val".to_string()),
            ]
        );
        assert!(overlay.build_server_command(&req).unwrap().is_none());
    }

    #[test]
    fn discover_sleep_sites_dedups_locs_and_extracts_delta_ns() {
        let events = vec![
            CanonicalEvent {
                step: 1,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::Step,
                op: "line".to_string(),
                loc: "a.py:1".to_string(),
                res: String::new(),
                detail: String::new(),
            },
            CanonicalEvent {
                step: 2,
                t: 0,
                tid: "T0".to_string(),
                kind: EventKind::Sleep,
                op: "time.sleep".to_string(),
                loc: "a.py:10".to_string(),
                res: String::new(),
                detail: "delta_ns=2500000 arg=0.0025".to_string(),
            },
            CanonicalEvent {
                step: 3,
                t: 2500000,
                tid: "T1".to_string(),
                kind: EventKind::Sleep,
                op: "time.sleep".to_string(),
                loc: "a.py:10".to_string(),
                res: String::new(),
                detail: "delta_ns=999".to_string(),
            },
            CanonicalEvent {
                step: 4,
                t: 2500100,
                tid: "T1".to_string(),
                kind: EventKind::Step,
                op: "queue.timedGet".to_string(),
                loc: "a.py:22".to_string(),
                res: String::new(),
                detail: "timeout".to_string(),
            },
            CanonicalEvent {
                step: 5,
                t: 2500200,
                tid: "T1".to_string(),
                kind: EventKind::Sleep,
                op: "LockSupport.parkNanos".to_string(),
                loc: "Worker.java:40".to_string(),
                res: String::new(),
                detail: "duration_ns=7500000".to_string(),
            },
        ];

        let sites = discover_sleep_sites(&events);
        assert_eq!(sites.len(), 3);
        assert_eq!(sites[0].loc, "a.py:10");
        assert_eq!(sites[0].step, 2);
        assert_eq!(sites[0].delta_ns, Some(2_500_000));
        assert_eq!(sites[1].loc, "a.py:22");
        assert_eq!(sites[1].delta_ns, None);
        assert_eq!(sites[2].loc, "Worker.java:40");
        assert_eq!(sites[2].delta_ns, Some(7_500_000));
    }

    #[test]
    fn execute_sleep_sweep_detects_flips_and_cleans_up_passing_forks() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let req = base_req("WorkerTest");

        let report = execute_sleep_sweep(&store, &SleepMockAdapter, &req).unwrap();
        assert_eq!(report.baseline_status, RunStatus::Pass);
        assert_eq!(report.discovered_sites.len(), 2);
        // 3 fork probes per site + 1 starve probe for the plain `Thread.sleep` site only.
        assert_eq!(report.probes.len(), 7);
        let probe_run_ids: std::collections::HashSet<&str> =
            report.probes.iter().map(|p| p.run_id.as_str()).collect();
        assert_eq!(probe_run_ids.len(), 7, "all 7 probes must have distinct run_ids");
        let starve = report
            .probes
            .iter()
            .find(|p| p.mode == SleepScaleMode::Starve)
            .unwrap();
        assert_eq!(starve.site.loc, "WorkerTest.java:20");
        assert!(!starve.flipped);
        assert_eq!(starve.seed, Some(STARVE_PROBE_SEEDS - 1));
        assert_eq!(report.flipping_sites.len(), 2);
        assert_eq!(report.flipping_sites[0].loc, "WorkerTest.java:20");
        assert_eq!(report.flipping_sites[1].loc, "WorkerTest.java:35");

        // Baseline + 2 flipped failing runs retained; 4 passing intermediate runs deleted.
        assert_eq!(report.retained_run_ids.len(), 3);
        let listed = store.list_runs(None, None, 0).unwrap();
        assert_eq!(listed.len(), 3);

        let zero_x_probe = report
            .probes
            .iter()
            .find(|p| p.site.loc == "WorkerTest.java:20" && p.mode == SleepScaleMode::ZeroX)
            .unwrap();
        assert!(zero_x_probe.flipped);
        assert_eq!(zero_x_probe.fork_from_step, 1);
        // F-PREEMPT-80: the scaling is recorded, so `rewind replay` of the probe re-applies it.
        let (zero_x_rec, _) = store.read_run_record(&zero_x_probe.run_id).unwrap();
        assert_eq!(
            zero_x_rec.perturbations.sleep_scale_factor.as_deref(),
            Some("0x")
        );
        assert_eq!(
            zero_x_rec.perturbations.sleep_scale_site.as_deref(),
            Some("WorkerTest.java:20")
        );

        let never_probe = report
            .probes
            .iter()
            .find(|p| p.site.loc == "WorkerTest.java:35" && p.mode == SleepScaleMode::Never)
            .unwrap();
        assert!(never_probe.flipped);
        assert_eq!(never_probe.status, RunStatus::Timeout);
        assert_eq!(never_probe.fork_from_step, 2);
    }

    #[test]
    fn starve_probe_runs_full_seeds_and_flips_only_on_starved_timing_margin() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let req = base_req("SleepSync");

        let report = execute_sleep_sweep(&store, &StarveMockAdapter, &req).unwrap();
        assert_eq!(report.baseline_status, RunStatus::Pass);
        assert_eq!(report.discovered_sites.len(), 1);
        assert_eq!(report.discovered_sites[0].delta_ns, Some(50_000_000));
        // No fork flips (the baseline's worker finished before the sleep); the starve probe flips.
        assert_eq!(report.probes.len(), 4);
        assert!(report
            .probes
            .iter()
            .filter(|p| p.mode != SleepScaleMode::Starve)
            .all(|p| !p.flipped));
        let starve = report
            .probes
            .iter()
            .find(|p| p.mode == SleepScaleMode::Starve)
            .unwrap();
        assert!(starve.flipped);
        assert_eq!(starve.status, RunStatus::Fail);
        assert_eq!(starve.seed, Some(2));
        assert_eq!(starve.timing_margin_ns, Some(50_000_000));
        assert_eq!(starve.fork_from_step, 0);
        assert_eq!(report.flipping_sites.len(), 1);
        assert_eq!(report.flipping_sites[0].loc, "SleepSync.java:20");
        assert_eq!(report.original_race_flips, 1);

        // Baseline + the unrelated seed-1 failure + the flipping seed-2 run are retained.
        assert_eq!(report.retained_run_ids.len(), 3);
        let (rec, _) = store.read_run_record(&starve.run_id).unwrap();
        assert_eq!(rec.seed, 2);
        assert_eq!(rec.perturbations.sleep_scale_factor.as_deref(), Some("starve"));
        assert_eq!(
            rec.perturbations.sleep_scale_site.as_deref(),
            Some("SleepSync.java:20")
        );
    }

    #[test]
    fn starve_probe_is_jvm_only() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let mut req = base_req("SleepSync");
        req.runtime = RuntimeKind::Python;
        let report = execute_sleep_sweep(&store, &StarveMockAdapter, &req).unwrap();
        assert!(report.probes.iter().all(|p| p.mode != SleepScaleMode::Starve));
        assert!(report.flipping_sites.is_empty());
    }

    #[test]
    fn recorded_sleep_scale_is_exported_to_the_worker_env() {
        // F-PREEMPT-80: replay rebuilds the request from run.json; the worker env must follow it.
        let mut req = base_req("SleepSync");
        req.perturbations.sleep_scale_factor = Some("starve".to_string());
        req.perturbations.sleep_scale_site = Some("SleepSync.java:20".to_string());
        let env = crate::runner::build_worker_env_map(&req, &[]);
        assert_eq!(env.get("REWIND_SLEEP_SCALE").map(String::as_str), Some("starve"));
        assert_eq!(
            env.get("REWIND_SLEEP_SITE").map(String::as_str),
            Some("SleepSync.java:20")
        );
        let plain = crate::runner::build_worker_env_map(&base_req("SleepSync"), &[]);
        assert!(!plain.contains_key("REWIND_SLEEP_SCALE"));
        assert!(!plain.contains_key("REWIND_SLEEP_SITE"));
    }

    #[test]
    fn execute_sleep_sweep_with_signature_tags_perturbation_vs_original_race_flips() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let req = base_req("WorkerTest");
        let sig = ExpectedSignature::from_exprs(&["assert:race exposed at 0x sleep".to_string()]);

        let report =
            execute_sleep_sweep_with_signature(&store, &SleepMockAdapter, &req, Some(&sig))
                .unwrap();

        assert_eq!(report.perturbation_induced_flips, 1);
        assert_eq!(report.original_race_flips, 1);
        assert_eq!(report.signature_matched_runs, 1);
        assert_eq!(report.unmatched_failures, 1);

        let zero_x_probe = report
            .probes
            .iter()
            .find(|p| p.site.loc == "WorkerTest.java:20" && p.mode == SleepScaleMode::ZeroX)
            .unwrap();
        assert_eq!(zero_x_probe.perturbation_induced, None);
        assert_eq!(zero_x_probe.perturbation_kind, None);
        assert_eq!(zero_x_probe.signature_matched, Some(true));

        let never_probe = report
            .probes
            .iter()
            .find(|p| p.site.loc == "WorkerTest.java:35" && p.mode == SleepScaleMode::Never)
            .unwrap();
        assert_eq!(never_probe.perturbation_induced, Some(true));
        assert_eq!(
            never_probe.perturbation_kind.as_deref(),
            Some("sleep_sweep:never")
        );
        assert_eq!(never_probe.signature_matched, Some(false));

        // Persisted RunRecord on disk reflects the same tags.
        let (never_rec, _) = store.read_run_record(&never_probe.run_id).unwrap();
        assert_eq!(never_rec.perturbation_induced, Some(true));
        assert_eq!(
            never_rec.perturbation_kind.as_deref(),
            Some("sleep_sweep:never")
        );
        assert_eq!(never_rec.signature_matched, Some(false));

        let (zero_x_rec, _) = store.read_run_record(&zero_x_probe.run_id).unwrap();
        assert_eq!(zero_x_rec.perturbation_induced, None);
        assert_eq!(zero_x_rec.signature_matched, Some(true));
    }

    struct InvalidProbeMockAdapter {
        mode: &'static str,
    }

    impl WorkerAdapter for InvalidProbeMockAdapter {
        fn build_command(
            &self,
            _req: &RunRequest,
            _run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let mode = self.mode;
            let script = format!(
                r#"
cfg="$REWIND_CONFIG"
run_dir=$(sed -n 's/.*"runDir": *"\([^"]*\)".*/\1/p' "$cfg")
run_mode=$(sed -n 's/.*"mode": *"\([^"]*\)".*/\1/p' "$cfg")
cat > "$run_dir/events.jsonl" <<EOF
{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":"ok"}}
{{"step":1,"t":10,"tid":"T0","kind":"SLEEP","op":"Thread.sleep","loc":"SleepBug.java:15","res":"","detail":"delta_ns=5000000"}}
EOF

if [ "{mode}" = "invalid_baseline" ] && [ "$run_mode" = "run" ]; then
  cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"harness_error","exitCode":2,"steps":0,"virtualTimeNs":0,"failure":{{"kind":"harness_error","message":"classpath missing","step":null,"thread":null,"location":null,"deadlock":null,"divergence":null}}}}
EOF
  exit 2
fi

if [ "$run_mode" = "fork" ] || ([ "{mode}" = "invalid_starve_margin" ] && [ "$REWIND_SLEEP_SCALE" = "starve" ]); then
  if [ "{mode}" = "invalid_probes" ]; then
    case "$REWIND_SLEEP_SCALE" in
      0x)
        cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"harness_error","exitCode":2,"steps":0,"virtualTimeNs":0,"failure":{{"kind":"harness_error","message":"agent crash","step":null,"thread":null,"location":null,"deadlock":null,"divergence":null}}}}
EOF
        exit 2
        ;;
      2x)
        cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"divergence","exitCode":1,"steps":1,"virtualTimeNs":10,"failure":{{"kind":"divergence","message":"replay diverged","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
        exit 1
        ;;
      never)
        cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"timeout","exitCode":1,"steps":1000,"virtualTimeNs":10,"failure":{{"kind":"step_budget_exhausted","message":"max_steps exceeded","step":1000,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
        exit 1
        ;;
    esac
  elif [ "{mode}" = "invalid_starve_margin" ]; then
    if [ "$REWIND_SLEEP_SCALE" = "starve" ]; then
      cat >> "$run_dir/events.jsonl" <<EOF
{{"step":2,"t":5000000,"tid":"T0","kind":"STEP","op":"diag.timing_margin","loc":"SleepBug.java:15","res":"timing_margin","detail":"timing_margin sleep_starved=true margin_ns=5000000"}}
EOF
      cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"error","exitCode":1,"steps":2,"virtualTimeNs":5000000,"failure":{{"kind":"instrumentation_abort","message":"aborted","step":2,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}
EOF
      exit 1
    fi
  fi
fi

cat > "$run_dir/.worker_result.json" <<EOF
{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":5000010,"failure":null}}
EOF
exit 0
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

    #[test]
    fn ah_rust_01_sleep_sweep_excludes_invalid_outcomes_from_flips() {
        // 1. Fork probes hitting HarnessError, Divergence, and StepBudgetExhausted must NOT
        //    count as flips, must populate invalid_probes + outcome_breakdown, and mark inconclusive.
        let dir1 = tempdir().unwrap();
        let store1 = RunStore::new(dir1.path().to_path_buf());
        let mut req1 = base_req("SleepBug");
        req1.runtime = RuntimeKind::Python;
        let rep1 = execute_sleep_sweep(
            &store1,
            &InvalidProbeMockAdapter {
                mode: "invalid_probes",
            },
            &req1,
        )
        .unwrap();
        assert_eq!(rep1.baseline_outcome, Some(OutcomeClass::TargetPass));
        assert!(rep1.flipping_sites.is_empty(), "{rep1:?}");
        assert_eq!(rep1.original_race_flips, 0);
        assert_eq!(rep1.perturbation_induced_flips, 0);
        assert_eq!(rep1.invalid_probes, 3);
        assert!(rep1.inconclusive);
        assert!(rep1.inconclusive_reason.is_some());
        assert_eq!(rep1.outcome_breakdown.target_pass, 1);
        assert_eq!(rep1.outcome_breakdown.harness_error, 1);
        assert_eq!(rep1.outcome_breakdown.instrumentation_abort, 1);
        assert_eq!(rep1.outcome_breakdown.step_budget_exhausted, 1);
        assert!(rep1.probes.iter().all(|p| !p.flipped));
        assert_eq!(
            rep1.probes[0].outcome_class,
            Some(OutcomeClass::HarnessError)
        );
        assert_eq!(
            rep1.probes[1].outcome_class,
            Some(OutcomeClass::InstrumentationAbort)
        );
        assert_eq!(
            rep1.probes[2].outcome_class,
            Some(OutcomeClass::StepBudgetExhausted)
        );
        assert_eq!(rep1.retained_run_ids.len(), 4);

        // 2. Invalid baseline (HarnessError) aborts immediately as inconclusive with 0 probes.
        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().to_path_buf());
        let rep2 = execute_sleep_sweep(
            &store2,
            &InvalidProbeMockAdapter {
                mode: "invalid_baseline",
            },
            &req1,
        )
        .unwrap();
        assert!(rep2.inconclusive);
        assert_eq!(rep2.baseline_outcome, Some(OutcomeClass::HarnessError));
        assert!(rep2.probes.is_empty());
        assert!(rep2.flipping_sites.is_empty());
        assert_eq!(rep2.outcome_breakdown.harness_error, 1);

        // 3. Starve probe ending in InstrumentationAbort with diag.timing_margin must NOT flip.
        let dir3 = tempdir().unwrap();
        let store3 = RunStore::new(dir3.path().to_path_buf());
        let req_jvm = base_req("SleepBug");
        let rep3 = execute_sleep_sweep(
            &store3,
            &InvalidProbeMockAdapter {
                mode: "invalid_starve_margin",
            },
            &req_jvm,
        )
        .unwrap();
        assert!(rep3.flipping_sites.is_empty(), "{rep3:?}");
        assert!(rep3.inconclusive);
        assert_eq!(rep3.outcome_breakdown.instrumentation_abort, 4);
    }
}
