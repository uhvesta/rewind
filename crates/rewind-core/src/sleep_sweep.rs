//! Sleep-site discovery and fork-based sleep scaling sweep (`0x`, `2x`, `never`).

use crate::runner::{execute_single_run, RunMode, RunRequest, WorkerAdapter, WorkerCommand};
use crate::schema::{
    tag_perturbation_and_signature, CanonicalEvent, EventKind, ExpectedSignature, RunStatus,
    StrategyKind,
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
}

impl SleepScaleMode {
    /// Wire value passed via `REWIND_SLEEP_SCALE`.
    pub fn as_str(self) -> &'static str {
        match self {
            SleepScaleMode::ZeroX => "0x",
            SleepScaleMode::TwoX => "2x",
            SleepScaleMode::Never => "never",
        }
    }
}

impl fmt::Display for SleepScaleMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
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
    pub flipped: bool,
    pub failure_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perturbation_induced: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perturbation_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_matched: Option<bool>,
}

/// Summary report returned by [`execute_sleep_sweep`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SleepSweepReport {
    pub baseline_run_id: String,
    pub baseline_status: RunStatus,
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
            delta_ns: extract_delta_ns(&ev.detail),
            detail: ev.detail.clone(),
        });
    }
    sites
}

/// Run a seed-0 baseline, discover sleep sites, and fork each site under `0x`, `2x`, and `never`
/// sleep scaling to detect timing-dependent races and timeouts.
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
    let mut retained_run_ids = vec![baseline_rec.run_id.clone()];
    let mut perturbation_induced_flips = 0usize;
    let mut original_race_flips = 0usize;
    let mut signature_matched_runs = 0usize;
    let mut unmatched_failures = 0usize;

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
            let raw_flipped = probe_rec.status.is_pass() != baseline_rec.status.is_pass();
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
            if probe_rec.signature_matched == Some(true) {
                signature_matched_runs += 1;
            } else if !probe_rec.status.is_pass() && probe_rec.signature_matched == Some(false) {
                unmatched_failures += 1;
            }

            if flipped || !probe_rec.status.is_pass() {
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
                flipped,
                failure_message,
                perturbation_induced: probe_rec.perturbation_induced,
                perturbation_kind: probe_rec.perturbation_kind,
                signature_matched: probe_rec.signature_matched,
            });
        }
    }

    Ok(SleepSweepReport {
        baseline_run_id: baseline_rec.run_id,
        baseline_status: baseline_rec.status,
        discovered_sites,
        probes,
        flipping_sites,
        retained_run_ids,
        perturbation_induced_flips,
        original_race_flips,
        signature_matched_runs,
        unmatched_failures,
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
        assert_eq!(report.probes.len(), 6);
        let probe_run_ids: std::collections::HashSet<&str> =
            report.probes.iter().map(|p| p.run_id.as_str()).collect();
        assert_eq!(probe_run_ids.len(), 6, "all 6 probes must have distinct run_ids");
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
}
