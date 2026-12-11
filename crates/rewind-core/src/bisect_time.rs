//! Virtual-clock time-bomb binary search and epoch preset probing.

use crate::runner::{execute_single_run, RunMode, RunRequest, WorkerAdapter};
use crate::schema::{ClockEpoch, RunRecord, RunStatus};
use crate::sleep_sweep::EnvOverlayAdapter;
use crate::store::RunStore;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

/// Millisecond threshold separating plain integer Unix seconds from Unix milliseconds.
const PLAIN_MILLIS_THRESHOLD: i64 = 100_000_000_000;

/// Canonical UTC epoch in milliseconds for a [`ClockEpoch`] preset.
pub fn clock_epoch_preset_ms(preset: ClockEpoch) -> i64 {
    match preset {
        ClockEpoch::Midnight => 1_781_567_999_500,
        ClockEpoch::LeapDay => 1_709_251_199_500,
        ClockEpoch::Y2038 => 2_147_483_646_500,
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
    if integer.abs() >= PLAIN_MILLIS_THRESHOLD {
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

fn cleanup_run(store: &RunStore, run_id: &str) {
    let _ = store.delete_run(run_id);
}

/// Binary-search `[cfg.from_epoch_ms, cfg.to_epoch_ms]` to pinpoint a virtual-clock transition
/// within `cfg.tolerance_ms.max(1)`, retaining `first_fail_run_id` and cleaning up passing runs.
pub fn execute_bisect_time(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    cfg: &BisectTimeConfig,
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
            let rec = probe_at_epoch(store, adapter, template_req, epoch_ms, Some(preset))?;
            probes_executed += 1;
            let passed = rec.status.is_pass();
            if passed {
                cleanup_run(store, &rec.run_id);
            }
            preset_results.push(PresetProbeResult {
                preset,
                epoch_ms,
                epoch_utc: format_epoch_utc(epoch_ms),
                run_id: rec.run_id,
                status: rec.status,
                passed,
            });
        }
    }

    let from_rec = probe_at_epoch(store, adapter, template_req, cfg.from_epoch_ms, None)?;
    probes_executed += 1;
    let from_status = from_rec.status;

    if cfg.from_epoch_ms == cfg.to_epoch_ms {
        let passed = from_status.is_pass();
        let first_fail_run_id = if passed {
            cleanup_run(store, &from_rec.run_id);
            None
        } else {
            Some(from_rec.run_id)
        };
        return Ok(BisectTimeReport {
            from_epoch_ms: cfg.from_epoch_ms,
            to_epoch_ms: cfg.to_epoch_ms,
            from_status,
            to_status: from_status,
            transition_found: false,
            last_pass_epoch_ms: passed.then_some(cfg.from_epoch_ms),
            last_pass_utc: passed.then(|| format_epoch_utc(cfg.from_epoch_ms)),
            first_fail_epoch_ms: (!passed).then_some(cfg.from_epoch_ms),
            first_fail_utc: (!passed).then(|| format_epoch_utc(cfg.from_epoch_ms)),
            first_fail_run_id,
            probes_executed,
            preset_results,
        });
    }

    let to_rec = probe_at_epoch(store, adapter, template_req, cfg.to_epoch_ms, None)?;
    probes_executed += 1;
    let to_status = to_rec.status;

    let from_pass = from_status.is_pass();
    let to_pass = to_status.is_pass();

    if from_pass == to_pass {
        if from_pass {
            cleanup_run(store, &from_rec.run_id);
            cleanup_run(store, &to_rec.run_id);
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
            });
        } else {
            cleanup_run(store, &to_rec.run_id);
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
            });
        }
    }

    let mut lo = cfg.from_epoch_ms;
    let mut hi = cfg.to_epoch_ms;

    if from_pass && !to_pass {
        cleanup_run(store, &from_rec.run_id);
        let mut fail_run_id = to_rec.run_id;

        while hi.saturating_sub(lo) > tol {
            let mid = lo + (hi - lo) / 2;
            if mid == lo || mid == hi {
                break;
            }
            let mid_rec = probe_at_epoch(store, adapter, template_req, mid, None)?;
            probes_executed += 1;
            if mid_rec.status.is_pass() {
                cleanup_run(store, &mid_rec.run_id);
                lo = mid;
            } else {
                cleanup_run(store, &fail_run_id);
                fail_run_id = mid_rec.run_id;
                hi = mid;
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
        });
    }

    // Reverse transition: `from` fails and `to` passes.
    cleanup_run(store, &to_rec.run_id);
    let mut fail_run_id = from_rec.run_id;
    while hi.saturating_sub(lo) > tol {
        let mid = lo + (hi - lo) / 2;
        if mid == lo || mid == hi {
            break;
        }
        let mid_rec = probe_at_epoch(store, adapter, template_req, mid, None)?;
        probes_executed += 1;
        if mid_rec.status.is_pass() {
            cleanup_run(store, &mid_rec.run_id);
            hi = mid;
        } else {
            cleanup_run(store, &fail_run_id);
            fail_run_id = mid_rec.run_id;
            lo = mid;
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
    if cfg.min_delay_ms > cfg.max_delay_ms {
        bail!(
            "queue-delay bisect invalid range: min ({}) > max ({})",
            cfg.min_delay_ms,
            cfg.max_delay_ms
        );
    }

    let tol = cfg.tolerance_ms.max(1);
    let mut probes_executed = 0usize;

    let min_rec = probe_at_queue_delay(store, adapter, template_req, cfg.min_delay_ms)?;
    probes_executed += 1;
    let min_status = min_rec.status;

    if cfg.min_delay_ms == cfg.max_delay_ms {
        let passed = min_status.is_pass();
        let first_fail_run_id = if passed {
            cleanup_run(store, &min_rec.run_id);
            None
        } else {
            Some(min_rec.run_id)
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
        });
    }

    let max_rec = probe_at_queue_delay(store, adapter, template_req, cfg.max_delay_ms)?;
    probes_executed += 1;
    let max_status = max_rec.status;

    let min_pass = min_status.is_pass();
    let max_pass = max_status.is_pass();

    if min_pass == max_pass {
        if min_pass {
            cleanup_run(store, &min_rec.run_id);
            cleanup_run(store, &max_rec.run_id);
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
            });
        } else {
            cleanup_run(store, &max_rec.run_id);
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
            });
        }
    }

    let mut lo = cfg.min_delay_ms;
    let mut hi = cfg.max_delay_ms;

    if min_pass && !max_pass {
        cleanup_run(store, &min_rec.run_id);
        let mut fail_run_id = max_rec.run_id;

        while hi.saturating_sub(lo) > tol {
            let mid = lo + (hi - lo) / 2;
            if mid == lo || mid == hi {
                break;
            }
            let mid_rec = probe_at_queue_delay(store, adapter, template_req, mid)?;
            probes_executed += 1;
            if mid_rec.status.is_pass() {
                cleanup_run(store, &mid_rec.run_id);
                lo = mid;
            } else {
                cleanup_run(store, &fail_run_id);
                fail_run_id = mid_rec.run_id;
                hi = mid;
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
        });
    }

    // Reverse transition: `min_delay_ms` fails and `max_delay_ms` passes.
    let mut fail_run_id = min_rec.run_id;
    let mut pass_run_id = max_rec.run_id;
    while hi.saturating_sub(lo) > tol {
        let mid = lo + (hi - lo) / 2;
        if mid == lo || mid == hi {
            break;
        }
        let mid_rec = probe_at_queue_delay(store, adapter, template_req, mid)?;
        probes_executed += 1;
        if mid_rec.status.is_pass() {
            cleanup_run(store, &pass_run_id);
            pass_run_id = mid_rec.run_id;
            hi = mid;
        } else {
            cleanup_run(store, &fail_run_id);
            fail_run_id = mid_rec.run_id;
            lo = mid;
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
        let report = execute_queue_delay_bisect(&store, &adapter, &base_req(), &cfg).unwrap();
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
        let report = execute_queue_delay_bisect(&store, &adapter, &base_req(), &cfg).unwrap();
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
}
