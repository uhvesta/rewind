//! Manifest-driven single-factor environment perturbation sweep.

use crate::manifest::InputManifest;
use crate::runner::{
    execute_single_run, LaunchPolicyRefAdapter, RunMode, RunRequest, WorkerAdapter,
};
use crate::schema::{classify_outcome, OutcomeBreakdown, OutcomeClass, RunStatus};
use crate::sleep_sweep::EnvOverlayAdapter;
use crate::store::RunStore;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;

/// Environment perturbation dimension tested in isolation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvFactorKind {
    Timezone,
    Locale,
    VirtualCpus,
    EmptyHome,
    EmptyPath,
    ListdirShuffle,
}

impl EnvFactorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EnvFactorKind::Timezone => "timezone",
            EnvFactorKind::Locale => "locale",
            EnvFactorKind::VirtualCpus => "virtual_cpus",
            EnvFactorKind::EmptyHome => "empty_home",
            EnvFactorKind::EmptyPath => "empty_path",
            EnvFactorKind::ListdirShuffle => "listdir_shuffle",
        }
    }
}

impl fmt::Display for EnvFactorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Extract `(language, country)` from a POSIX (`lang[_COUNTRY][.codeset][@modifier]`) or
/// BCP-47 (`lang[-Script][-REGION]`) locale string, stripping `.codeset` and `@modifier` suffixes.
pub fn posix_locale_language_and_country(locale: &str) -> (&str, &str) {
    let trimmed = locale.trim();
    let without_modifier = trimmed.split_once('@').map_or(trimmed, |(prefix, _)| prefix);
    let base = without_modifier
        .split_once('.')
        .map_or(without_modifier, |(prefix, _)| prefix);
    if base.is_empty()
        || base.eq_ignore_ascii_case("ROOT")
        || base == "C"
        || base == "POSIX"
    {
        return ("", "");
    }
    if let Some((lang, rest)) = base.split_once('_').or_else(|| base.split_once('-')) {
        if let Some((mid, last)) = rest.split_once('_').or_else(|| rest.split_once('-')) {
            if mid.len() == 4 && mid.chars().all(|c| c.is_ascii_alphabetic()) {
                return (lang, last);
            }
            return (lang, mid);
        }
        (lang, rest)
    } else {
        (base, "")
    }
}

/// Result of perturbing a single environment factor.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvFactorResult {
    pub factor: EnvFactorKind,
    pub value: String,
    pub observed_in_manifest: bool,
    pub run_id: String,
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_class: Option<OutcomeClass>,
    pub flipped: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pruned: bool,
    pub failure_message: Option<String>,
}

/// Summary report returned by [`execute_sweep_env`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepEnvReport {
    pub baseline_run_id: String,
    pub baseline_status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_outcome: Option<OutcomeClass>,
    pub manifest_used: bool,
    pub factors_tested: Vec<EnvFactorResult>,
    pub flipping_factors: Vec<EnvFactorResult>,
    pub retained_run_ids: Vec<String>,
    #[serde(default)]
    pub inconclusive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inconclusive_reason: Option<String>,
    #[serde(default)]
    pub outcome_breakdown: OutcomeBreakdown,
}

fn manifest_is_empty(m: &InputManifest) -> bool {
    m.files_read.is_empty()
        && m.env_read.is_empty()
        && m.clock_reads == 0
        && m.entropy_reads == 0
        && m.network_endpoints.is_empty()
        && m.subprocesses.is_empty()
        && m.modules_loaded.is_empty()
        && m.capabilities.is_empty()
}

fn any_env_key(m: &InputManifest, keys: &[&str]) -> bool {
    m.env_read
        .keys()
        .any(|k| keys.iter().any(|target| k.eq_ignore_ascii_case(target)))
}

fn any_module_contains(m: &InputManifest, needles: &[&str]) -> bool {
    m.modules_loaded.keys().any(|mod_name| {
        let lower = mod_name.to_ascii_lowercase();
        needles.iter().any(|n| lower.contains(n))
    })
}

fn any_capability_contains(m: &InputManifest, needles: &[&str]) -> bool {
    m.capabilities.keys().any(|cap| {
        let lower = cap.to_ascii_lowercase();
        needles.iter().any(|n| lower.contains(n))
    })
}

fn is_factor_observed(m: &InputManifest, factor: EnvFactorKind) -> bool {
    match factor {
        EnvFactorKind::Timezone => {
            m.clock_reads > 0
                || any_env_key(m, &["TZ", "TZDIR", "TIMEZONE"])
                || any_module_contains(m, &["datetime", "zoneinfo", "pytz", "timezone", "java.time"])
                || any_capability_contains(m, &["clock", "time", "timezone"])
        }
        EnvFactorKind::Locale => {
            any_env_key(
                m,
                &[
                    "LANG",
                    "LC_ALL",
                    "LC_CTYPE",
                    "LC_TIME",
                    "LC_NUMERIC",
                    "LC_COLLATE",
                    "LC_MESSAGES",
                ],
            ) || any_module_contains(m, &["locale", "gettext", "unicodedata", "java.util.locale", "java.text"])
                || any_capability_contains(m, &["locale", "i18n"])
        }
        EnvFactorKind::VirtualCpus => {
            any_env_key(
                m,
                &[
                    "NUMBER_OF_PROCESSORS",
                    "OMP_NUM_THREADS",
                    "GOMAXPROCS",
                    "RAYON_NUM_THREADS",
                ],
            ) || any_module_contains(
                m,
                &[
                    "threading",
                    "multiprocessing",
                    "concurrent",
                    "java.lang.runtime",
                    "java.util.concurrent",
                ],
            ) || any_capability_contains(m, &["cpu", "thread", "concurrency", "multiprocessing"])
        }
        EnvFactorKind::EmptyHome => {
            any_env_key(
                m,
                &[
                    "HOME",
                    "USERPROFILE",
                    "XDG_CONFIG_HOME",
                    "XDG_DATA_HOME",
                    "XDG_CACHE_HOME",
                ],
            ) || any_capability_contains(m, &["home", "user_dir"])
        }
        EnvFactorKind::EmptyPath => {
            !m.subprocesses.is_empty()
                || any_env_key(m, &["PATH", "PATHEXT"])
                || any_module_contains(m, &["subprocess", "shutil", "processbuilder"])
                || any_capability_contains(m, &["subprocess", "exec", "process"])
        }
        EnvFactorKind::ListdirShuffle => {
            !m.files_read.is_empty()
                || any_module_contains(m, &["pathlib", "glob", "java.nio.file", "java.io.file"])
                || any_capability_contains(m, &["fs", "listdir", "filesystem", "dir"])
        }
    }
}

fn standard_factor_values() -> Vec<(EnvFactorKind, &'static str)> {
    vec![
        (EnvFactorKind::Timezone, "America/New_York"),
        (EnvFactorKind::Timezone, "Asia/Tokyo"),
        (EnvFactorKind::Locale, "tr_TR.UTF-8"),
        (EnvFactorKind::Locale, "de_DE.UTF-8"),
        (EnvFactorKind::VirtualCpus, "1"),
        (EnvFactorKind::VirtualCpus, "16"),
        (EnvFactorKind::EmptyHome, ""),
        (EnvFactorKind::EmptyPath, ""),
        (EnvFactorKind::ListdirShuffle, "true"),
    ]
}

/// Select single-factor perturbations from an optional [`InputManifest`].
///
/// When `manifest` is present and non-empty (and `all_factors` is `false`), only factors
/// whose input channels were observed in the manifest are returned. When `manifest` is
/// absent or empty (or `all_factors` is `true`), all standard factors are returned.
pub fn select_factors_from_manifest(
    manifest: Option<&InputManifest>,
    all_factors: bool,
) -> Vec<(EnvFactorKind, String, bool)> {
    let fallback = match manifest {
        None => true,
        Some(m) => manifest_is_empty(m),
    };

    let mut out = Vec::new();
    for (factor, val) in standard_factor_values() {
        let observed = manifest
            .map(|m| is_factor_observed(m, factor))
            .unwrap_or(false);
        if all_factors || fallback || observed {
            out.push((factor, val.to_string(), observed));
        }
    }
    out
}

/// Run a `template_req.seed` baseline, inspect `manifest_override` or `<baseline_run_dir>/manifest.json`,
/// execute single-factor perturbations one at a time, retain flipped runs, and clean up passing runs.
pub fn execute_sweep_env(
    store: &RunStore,
    adapter: &dyn WorkerAdapter,
    template_req: &RunRequest,
    manifest_override: Option<&Path>,
    all_factors: bool,
) -> Result<SweepEnvReport> {
    let mut baseline_req = template_req.clone();
    baseline_req.mode = RunMode::Check;
    baseline_req.seed = template_req.seed;
    baseline_req.pass_fast = false;
    baseline_req.no_cache = true;

    let baseline_rec = execute_single_run(store, adapter, &baseline_req)?;
    let baseline_class = classify_outcome(&baseline_rec);
    let baseline_dir = store.root().join(&baseline_rec.run_id);

    let mut outcome_breakdown = OutcomeBreakdown::default();
    outcome_breakdown.add_outcome(baseline_class);
    let retained_run_ids = vec![baseline_rec.run_id.clone()];

    if !baseline_class.is_valid_run() {
        let reason = format!(
            "baseline probe ended with {} instead of a valid target outcome",
            baseline_class
        );
        return Ok(SweepEnvReport {
            baseline_run_id: baseline_rec.run_id,
            baseline_status: baseline_rec.status,
            baseline_outcome: Some(baseline_class),
            manifest_used: false,
            factors_tested: Vec::new(),
            flipping_factors: Vec::new(),
            retained_run_ids,
            inconclusive: true,
            inconclusive_reason: Some(reason),
            outcome_breakdown,
        });
    }

    let manifest = if let Some(path) = manifest_override {
        Some(InputManifest::read_from_file(path)?)
    } else {
        let candidate = baseline_dir.join("manifest.json");
        if candidate.is_file() {
            Some(InputManifest::read_from_file(&candidate)?)
        } else {
            None
        }
    };

    let manifest_used = manifest.as_ref().is_some_and(|m| !manifest_is_empty(m));
    let planned = select_factors_from_manifest(manifest.as_ref(), all_factors);

    let mut factors_tested = Vec::new();
    let mut flipping_factors = Vec::new();
    let mut retained_run_ids = retained_run_ids;
    let mut deferred_cleanup: Vec<(usize, String)> = Vec::new();
    let mut first_invalid_reason: Option<String> = None;
    let base_policy = adapter.launch_policy_override();

    for (factor, value, observed_in_manifest) in planned {
        let mut req = template_req.clone();
        req.mode = RunMode::Check;
        req.seed = template_req.seed;
        req.pass_fast = false;
        req.no_cache = true;

        let mut env_overrides = Vec::new();
        let mut launch_policy = base_policy.clone();
        match factor {
            EnvFactorKind::Timezone => {
                req.timezone = value.clone();
                env_overrides.push(("TZ".to_string(), value.clone()));
            }
            EnvFactorKind::Locale => {
                req.locale = value.clone();
                env_overrides.push(("LANG".to_string(), value.clone()));
                env_overrides.push(("LC_ALL".to_string(), value.clone()));
            }
            EnvFactorKind::VirtualCpus => {
                req.virtual_cpus = value.parse::<u32>().unwrap_or(1);
                env_overrides.push(("REWIND_VIRTUAL_CPUS".to_string(), value.clone()));
            }
            EnvFactorKind::EmptyHome => {
                launch_policy.empty_home = true;
                launch_policy.no_warm_pool = true;
                env_overrides.push(("HOME".to_string(), String::new()));
            }
            EnvFactorKind::EmptyPath => {
                launch_policy.empty_path = true;
                launch_policy.no_warm_pool = true;
                env_overrides.push(("PATH".to_string(), String::new()));
            }
            EnvFactorKind::ListdirShuffle => {
                req.perturbations.listdir_shuffle = true;
                env_overrides.push(("REWIND_LISTDIR_SHUFFLE".to_string(), "true".to_string()));
            }
        }

        let overlay = EnvOverlayAdapter {
            inner: adapter,
            env_overrides,
        };
        let probe_adapter = LaunchPolicyRefAdapter::new(&overlay, launch_policy);
        let probe_rec = execute_single_run(store, &probe_adapter, &req)?;
        let probe_class = classify_outcome(&probe_rec);
        outcome_breakdown.add_outcome(probe_class);

        let flipped = probe_class.is_valid_run() && probe_class != baseline_class;
        if !probe_class.is_valid_run() && first_invalid_reason.is_none() {
            let val_disp = if value.is_empty() { "<empty>" } else { &value };
            first_invalid_reason = Some(format!(
                "factor {}={val_disp} probe ended with {} instead of a valid target outcome",
                factor, probe_class
            ));
        }
        let failure_message = probe_rec.failure.as_ref().map(|f| f.message.clone());

        let entry_idx = factors_tested.len();
        if flipped || probe_class != OutcomeClass::TargetPass {
            retained_run_ids.push(probe_rec.run_id.clone());
        } else {
            deferred_cleanup.push((entry_idx, probe_rec.run_id.clone()));
        }

        let entry = EnvFactorResult {
            factor,
            value,
            observed_in_manifest,
            run_id: probe_rec.run_id,
            status: probe_rec.status,
            outcome_class: Some(probe_class),
            flipped,
            pruned: false,
            failure_message,
        };

        if flipped {
            flipping_factors.push(entry.clone());
        }
        factors_tested.push(entry);
    }

    // Defer probe deletion until all probes in this sweep have allocated and executed
    // so run IDs are never recycled within the sweep, and mark pruned report entries explicitly.
    for (idx, run_id) in deferred_cleanup {
        if store.delete_run(&run_id).is_ok() {
            if let Some(entry) = factors_tested.get_mut(idx) {
                entry.run_id.clear();
                entry.pruned = true;
            }
        }
    }

    let inconclusive = outcome_breakdown.invalid_runs() > 0;
    let inconclusive_reason = if inconclusive { first_invalid_reason } else { None };

    Ok(SweepEnvReport {
        baseline_run_id: baseline_rec.run_id,
        baseline_status: baseline_rec.status,
        baseline_outcome: Some(baseline_class),
        manifest_used,
        factors_tested,
        flipping_factors,
        retained_run_ids,
        inconclusive,
        inconclusive_reason,
        outcome_breakdown,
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
    use tempfile::tempdir;

    struct LocaleMockAdapter {
        write_manifest: bool,
    }

    impl WorkerAdapter for LocaleMockAdapter {
        fn build_command(
            &self,
            req: &RunRequest,
            run_dir: &Path,
            _config_path: &Path,
        ) -> Result<WorkerCommand> {
            let manifest_snippet = if self.write_manifest {
                r#"
if [ ! -f "$run_dir/manifest.json" ]; then
  printf '%s\n' '{"schemaVersion":"rewind-manifest/v1","envRead":{"LC_ALL":"en_US.UTF-8"}}' > "$run_dir/manifest.json"
fi
"#
            } else {
                ""
            };
            let script = format!(
                r#"
run_dir="$1"
locale="$2"

{manifest_snippet}

printf '%s\n' "{{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"locale=$locale\"}}" > "$run_dir/events.jsonl"

if [ "$locale" = "tr_TR.UTF-8" ] || [ "$LC_ALL" = "tr_TR.UTF-8" ]; then
  printf '%s\n' '{{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{{"kind":"assertion","message":"Turkish-I case fold bug under tr_TR.UTF-8","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}}}' > "$run_dir/.worker_result.json"
  exit 1
fi

printf '%s\n' '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}' > "$run_dir/.worker_result.json"
exit 0
"#
            );

            Ok(WorkerCommand {
                program: "/bin/sh".to_string(),
                args: vec![
                    "-c".to_string(),
                    script,
                    "sh".to_string(),
                    run_dir.display().to_string(),
                    req.locale.clone(),
                ],
                env: Vec::new(),
                cwd: None,
            })
        }
    }

    fn base_req() -> RunRequest {
        RunRequest {
            runtime: RuntimeKind::Jvm,
            target: "LocaleBugTest".to_string(),
            mode: RunMode::Check,
            strategy: StrategyKind::Pct,
            seed: 0,
            depth: 2,
            max_steps: 1000,
            timeout_virtual_ns: 30_000_000_000,
            debug: false,
            inputs_hash: "sha256:env".to_string(),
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
    fn select_factors_filters_unobserved_and_falls_back_when_missing() {
        // Missing manifest -> falls back to all standard factors.
        let missing = select_factors_from_manifest(None, false);
        assert_eq!(missing.len(), 9);
        assert!(missing.iter().all(|(_, _, obs)| !*obs));

        // Empty manifest -> falls back to all standard factors.
        let empty = InputManifest::new();
        assert_eq!(select_factors_from_manifest(Some(&empty), false).len(), 9);

        // Manifest observing only clock_reads -> selects only Timezone.
        let mut clock_only = InputManifest::new();
        clock_only.clock_reads = 3;
        let selected = select_factors_from_manifest(Some(&clock_only), false);
        assert_eq!(selected.len(), 2);
        assert!(selected
            .iter()
            .all(|(f, _, obs)| *f == EnvFactorKind::Timezone && *obs));

        // all_factors=true overrides manifest filtering.
        let all = select_factors_from_manifest(Some(&clock_only), true);
        assert_eq!(all.len(), 9);
        assert_eq!(
            all.iter().filter(|(_, _, obs)| *obs).count(),
            2
        );
    }

    #[test]
    fn execute_sweep_env_filters_by_manifest_and_catches_turkish_locale_flip() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let report = execute_sweep_env(
            &store,
            &LocaleMockAdapter {
                write_manifest: true,
            },
            &base_req(),
            None,
            false,
        )
        .unwrap();

        assert!(report.manifest_used);
        // Only Locale (tr_TR.UTF-8, de_DE.UTF-8) was observed in baseline manifest.
        assert_eq!(report.factors_tested.len(), 2);
        assert!(report
            .factors_tested
            .iter()
            .all(|f| f.factor == EnvFactorKind::Locale && f.observed_in_manifest));
        assert_eq!(report.flipping_factors.len(), 1);
        assert_eq!(report.flipping_factors[0].value, "tr_TR.UTF-8");
        // Baseline + 1 flipped run retained; de_DE.UTF-8 passing run cleaned up.
        assert_eq!(report.retained_run_ids.len(), 2);
        assert_eq!(store.list_runs(None, None, 0).unwrap().len(), 2);
    }

    #[test]
    fn execute_sweep_env_falls_back_to_all_factors_when_manifest_missing() {
        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());

        let report = execute_sweep_env(
            &store,
            &LocaleMockAdapter {
                write_manifest: false,
            },
            &base_req(),
            None,
            false,
        )
        .unwrap();

        assert!(!report.manifest_used);
        assert_eq!(report.factors_tested.len(), 9);
        assert_eq!(report.flipping_factors.len(), 1);
        assert_eq!(report.flipping_factors[0].factor, EnvFactorKind::Locale);
        assert_eq!(report.flipping_factors[0].value, "tr_TR.UTF-8");
    }

    #[test]
    fn execute_sweep_env_preserves_nonzero_template_seed() {
        use std::sync::Mutex;

        struct SeedRecordingAdapter {
            inner: LocaleMockAdapter,
            recorded_seeds: Mutex<Vec<u64>>,
        }

        impl WorkerAdapter for SeedRecordingAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                config_path: &Path,
            ) -> Result<WorkerCommand> {
                self.recorded_seeds.lock().unwrap().push(req.seed);
                self.inner.build_command(req, run_dir, config_path)
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let mut req = base_req();
        req.seed = 42;

        let adapter = SeedRecordingAdapter {
            inner: LocaleMockAdapter {
                write_manifest: true,
            },
            recorded_seeds: Mutex::new(Vec::new()),
        };

        let report = execute_sweep_env(&store, &adapter, &req, None, false).unwrap();

        let seeds = adapter.recorded_seeds.lock().unwrap().clone();
        // 1 baseline + 2 Locale probes.
        assert_eq!(seeds, vec![42, 42, 42]);
        assert_eq!(
            store
                .read_run_record(&report.baseline_run_id)
                .unwrap()
                .0
                .seed,
            42
        );
        assert_eq!(report.flipping_factors.len(), 1);
        assert_eq!(
            store
                .read_run_record(&report.flipping_factors[0].run_id)
                .unwrap()
                .0
                .seed,
            42
        );
    }

    #[test]
    fn execute_sweep_env_rejects_invalid_baseline_and_excludes_invalid_probes_from_flips() {
        struct InvalidSweepAdapter {
            mode: &'static str,
        }

        impl WorkerAdapter for InvalidSweepAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let script = match (self.mode, req.locale == DEFAULT_LOCALE) {
                    ("invalid_baseline_tnr", true) => r#"
run_dir="$1"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":0,"virtualTimeNs":0,"targetReached":false,"failure":null}' > "$run_dir/.worker_result.json"
exit 0
"#,
                    ("invalid_probe_harness_error", true) => r#"
run_dir="$1"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"harness_error","exitCode":1,"steps":0,"virtualTimeNs":0,"failure":{"kind":"agent","message":"broken probe","step":0,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
exit 1
"#,
                    ("invalid_probe_harness_error", false) => r#"
run_dir="$1"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
if [ "$LC_ALL" = "tr_TR.UTF-8" ]; then
  echo '{"status":"harness_error","exitCode":1,"steps":0,"virtualTimeNs":0,"failure":{"kind":"agent","message":"broken probe","step":0,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
  exit 1
else
  echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
  exit 0
fi
"#,
                    _ => r#"
run_dir="$1"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
exit 0
"#,
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        "sh".to_string(),
                        run_dir.display().to_string(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        // 1. Baseline Pass with targetReached=false is invalid -> skip probes & report inconclusive.
        let dir1 = tempdir().unwrap();
        let store1 = RunStore::new(dir1.path().to_path_buf());
        let bad_base = execute_sweep_env(
            &store1,
            &InvalidSweepAdapter {
                mode: "invalid_baseline_tnr",
            },
            &base_req(),
            None,
            false,
        )
        .unwrap();
        assert!(bad_base.inconclusive);
        assert_eq!(bad_base.baseline_outcome, Some(OutcomeClass::TargetNotReached));
        assert!(bad_base.factors_tested.is_empty());
        assert!(bad_base.flipping_factors.is_empty());
        assert_eq!(bad_base.outcome_breakdown.invalid_runs(), 1);

        // 2. Valid passing baseline + HarnessError factor probe:
        //    must classify HarnessError, exclude from flipping_factors, and mark inconclusive.
        struct ProbeHarnessOnlyAdapter;
        impl WorkerAdapter for ProbeHarnessOnlyAdapter {
            fn build_command(
                &self,
                req: &RunRequest,
                run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let is_probe = req.locale != DEFAULT_LOCALE || req.timezone != DEFAULT_TIMEZONE || req.virtual_cpus != DEFAULT_VIRTUAL_CPUS || req.perturbations.listdir_shuffle;
                let script = if !is_probe {
                    r#"
run_dir="$1"
if [ "$HOME" = "" ] || [ "$PATH" = "" ]; then
  echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
  echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
  exit 0
fi
printf '%s\n' '{"schemaVersion":"rewind-manifest/v1","envRead":{"LC_ALL":"en_US.UTF-8"}}' > "$run_dir/manifest.json"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
exit 0
"#
                } else {
                    r#"
run_dir="$1"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
echo '{"status":"harness_error","exitCode":1,"steps":0,"virtualTimeNs":0,"failure":{"kind":"agent","message":"broken probe","step":0,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
exit 1
"#
                };
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        "sh".to_string(),
                        run_dir.display().to_string(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir2 = tempdir().unwrap();
        let store2 = RunStore::new(dir2.path().to_path_buf());
        let bad_probe = execute_sweep_env(
            &store2,
            &ProbeHarnessOnlyAdapter,
            &base_req(),
            None,
            false,
        )
        .unwrap();
        assert!(bad_probe.inconclusive);
        assert_eq!(bad_probe.baseline_outcome, Some(OutcomeClass::TargetPass));
        assert!(bad_probe.flipping_factors.is_empty());
        assert_eq!(bad_probe.factors_tested.len(), 2);
        assert!(bad_probe
            .factors_tested
            .iter()
            .all(|f| !f.flipped && f.outcome_class == Some(OutcomeClass::HarnessError)));
        assert_eq!(bad_probe.outcome_breakdown.harness_error, 2);
    }

    #[test]
    fn sweep_env_persists_empty_home_and_empty_path_launch_policy_and_defers_pruning() {
        use crate::runner::{load_recorded_launch_policy, LAUNCH_POLICY_FILENAME};
        use std::collections::BTreeSet;
        use std::sync::Mutex;

        struct EmptyEnvFlipAndPruningAdapter {
            store_root: std::path::PathBuf,
            dirs_seen_per_probe: Mutex<Vec<Vec<String>>>,
        }

        impl WorkerAdapter for EmptyEnvFlipAndPruningAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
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
run_dir="$1"
echo '{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}' > "$run_dir/events.jsonl"
if [ "${HOME-unset}" = "" ]; then
  echo '{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"empty HOME failed","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
  exit 1
fi
if [ "${PATH-unset}" = "" ]; then
  echo '{"status":"fail","exitCode":1,"steps":1,"virtualTimeNs":0,"failure":{"kind":"assertion","message":"empty PATH failed","step":1,"thread":"T0","location":null,"deadlock":null,"divergence":null}}' > "$run_dir/.worker_result.json"
  exit 1
fi
echo '{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}' > "$run_dir/.worker_result.json"
exit 0
"#;
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script.to_string(),
                        "sh".to_string(),
                        run_dir.display().to_string(),
                    ],
                    env: Vec::new(),
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().to_path_buf());
        let adapter = EmptyEnvFlipAndPruningAdapter {
            store_root: dir.path().to_path_buf(),
            dirs_seen_per_probe: Mutex::new(Vec::new()),
        };

        let report = execute_sweep_env(&store, &adapter, &base_req(), None, true).unwrap();
        assert_eq!(report.factors_tested.len(), 9);
        assert_eq!(report.flipping_factors.len(), 2);

        // During probe execution, directories must accumulate monotonically (deferred cleanup),
        // so passing probes are never deleted mid-sweep.
        let snapshots = adapter.dirs_seen_per_probe.lock().unwrap().clone();
        assert_eq!(snapshots.len(), 10); // 1 baseline + 9 factor probes
        for pair in snapshots.windows(2) {
            let prev: BTreeSet<&String> = pair[0].iter().collect();
            let curr: BTreeSet<&String> = pair[1].iter().collect();
            assert!(
                prev.is_subset(&curr) && curr.len() == prev.len() + 1,
                "expected monotonic allocation without mid-sweep deletion: prev={prev:?} curr={curr:?}"
            );
        }

        // Passing entries must be pruned cleanly on disk AND flagged `pruned: true` with empty `run_id`.
        for entry in &report.factors_tested {
            if entry.flipped {
                assert!(!entry.pruned);
                assert!(!entry.run_id.is_empty());
                assert!(store.resolve_run(&entry.run_id).is_ok());
            } else {
                assert!(entry.pruned, "expected passing factor {entry:?} to be pruned");
                assert!(entry.run_id.is_empty(), "pruned entry must clear run_id: {entry:?}");
            }
        }

        // Only baseline + EmptyHome + EmptyPath remain in the store.
        assert_eq!(store.list_runs(None, None, 0).unwrap().len(), 3);

        let empty_home_flip = report
            .flipping_factors
            .iter()
            .find(|f| f.factor == EnvFactorKind::EmptyHome)
            .unwrap();
        let empty_path_flip = report
            .flipping_factors
            .iter()
            .find(|f| f.factor == EnvFactorKind::EmptyPath)
            .unwrap();
        assert_ne!(empty_home_flip.run_id, empty_path_flip.run_id);
        assert_ne!(empty_home_flip.run_id, report.baseline_run_id);

        let (home_rec, home_dir) = store.read_run_record(&empty_home_flip.run_id).unwrap();
        let (path_rec, path_dir) = store.read_run_record(&empty_path_flip.run_id).unwrap();
        // Verify launch_policy.json persists even if .worker_config.json were absent.
        assert!(home_dir.join(LAUNCH_POLICY_FILENAME).is_file());
        assert!(path_dir.join(LAUNCH_POLICY_FILENAME).is_file());
        let _ = std::fs::remove_file(home_dir.join(".worker_config.json"));
        let _ = std::fs::remove_file(path_dir.join(".worker_config.json"));

        let loaded_home = load_recorded_launch_policy(&home_rec, Some(&home_dir));
        assert!(loaded_home.empty_home);
        assert!(!loaded_home.empty_path);
        assert!(loaded_home.no_warm_pool);

        let loaded_path = load_recorded_launch_policy(&path_rec, Some(&path_dir));
        assert!(!loaded_path.empty_home);
        assert!(loaded_path.empty_path);
        assert!(loaded_path.no_warm_pool);
    }

    #[test]
    fn posix_locale_language_and_country_strips_codeset_and_modifier_suffixes() {
        assert_eq!(posix_locale_language_and_country("tr_TR.UTF-8"), ("tr", "TR"));
        assert_eq!(
            posix_locale_language_and_country("de_DE.UTF-8@euro"),
            ("de", "DE")
        );
        assert_eq!(
            posix_locale_language_and_country("fr_FR.ISO8859-15@euro"),
            ("fr", "FR")
        );
        assert_eq!(posix_locale_language_and_country("sr_RS@latin"), ("sr", "RS"));
        assert_eq!(posix_locale_language_and_country("zh-Hans-CN"), ("zh", "CN"));
        assert_eq!(posix_locale_language_and_country("C.UTF-8"), ("", ""));
        assert_eq!(posix_locale_language_and_country("POSIX"), ("", ""));
        assert_eq!(posix_locale_language_and_country("ROOT"), ("", ""));
        assert_eq!(posix_locale_language_and_country("en_US"), ("en", "US"));
        assert_eq!(posix_locale_language_and_country("_TR"), ("", "TR"));
        assert_eq!(posix_locale_language_and_country("ja"), ("ja", ""));
    }

    #[test]
    fn sweep_env_preserves_explicit_tz_and_lang_overrides_under_scrub_env() {
        use std::path::PathBuf;
        use std::sync::Mutex;

        let _env_lock = crate::runner::tests::lock_clear_no_cache();
        let prev_canary = std::env::var_os("REWIND_M06_CANARY");
        std::env::set_var("REWIND_M06_CANARY", "parent_secret");
        struct ResetCanary(Option<std::ffi::OsString>);
        impl Drop for ResetCanary {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("REWIND_M06_CANARY", v),
                    None => std::env::remove_var("REWIND_M06_CANARY"),
                }
            }
        }
        let _canary_guard = ResetCanary(prev_canary);

        struct CaptureSweepAdapter {
            seen: Mutex<Vec<(String, String, String, String)>>,
            log_path: PathBuf,
        }
        impl WorkerAdapter for CaptureSweepAdapter {
            fn build_command(
                &self,
                _req: &RunRequest,
                run_dir: &Path,
                _config_path: &Path,
            ) -> Result<WorkerCommand> {
                let _ = self;
                let script = format!(
                    r#"
run_dir="$1"
log_file="$2"
echo '{{"step":0,"t":0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}}' > "$run_dir/events.jsonl"
printf '%s|%s|%s|%s\n' "${{TZ:-__UNSET__}}" "${{LANG:-__UNSET__}}" "${{LC_ALL:-__UNSET__}}" "${{REWIND_M06_CANARY:-__UNSET__}}" >> "$log_file"
echo '{{"status":"pass","exitCode":0,"steps":1,"virtualTimeNs":0,"failure":null}}' > "$run_dir/.worker_result.json"
"#
                );
                Ok(WorkerCommand {
                    program: "/bin/sh".to_string(),
                    args: vec![
                        "-c".to_string(),
                        script,
                        "sh".to_string(),
                        run_dir.display().to_string(),
                        self.log_path.display().to_string(),
                    ],
                    // Mirror real JvmWorker default adapter env (`("TZ", "UTC")` & `("LC_ALL", "C")`)
                    env: vec![
                        ("TZ".to_string(), "UTC".to_string()),
                        ("LC_ALL".to_string(), "C".to_string()),
                    ],
                    cwd: None,
                })
            }
        }

        let dir = tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let log_path = dir.path().join("observed_env.log");
        let adapter = CaptureSweepAdapter {
            seen: Mutex::new(Vec::new()),
            log_path: log_path.clone(),
        };
        let mut req = base_req();
        req.perturbations.scrub_env = true;

        let report = execute_sweep_env(&store, &adapter, &req, None, true).unwrap();
        assert_eq!(report.factors_tested.len(), 9);
        drop(adapter.seen);

        let lines: Vec<String> = std::fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        // 1 baseline + 9 factor probes = 10 invocations, all scrubbed of parent REWIND_M06_CANARY.
        assert_eq!(lines.len(), 10, "observed lines: {lines:?}");
        for line in &lines {
            assert!(
                line.ends_with("|__UNSET__"),
                "scrub_env must strip non-essential parent vars: {line}"
            );
        }
        assert!(
            lines.iter().any(|l| l.starts_with("America/New_York|")),
            "expected explicit Timezone sweep factor America/New_York to win over scrubbed default: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("Asia/Tokyo|")),
            "expected explicit Timezone sweep factor Asia/Tokyo: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("|tr_TR.UTF-8|tr_TR.UTF-8|")),
            "expected explicit Locale sweep factor tr_TR.UTF-8 for LANG and LC_ALL: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("|de_DE.UTF-8|de_DE.UTF-8|")),
            "expected explicit Locale sweep factor de_DE.UTF-8 for LANG and LC_ALL: {lines:?}"
        );
    }
}
